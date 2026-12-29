use super::*;

impl<P: Send + 'static, Fut: Future<Output = ()> + Send + 'static> RouterInner<P, Fut> {
    /// Recover one suspected actor outside the Router control loop.
    pub(super) async fn recover(&mut self, key: &ConversationKey, reason: String) {
        let (generation, context, range, queued, sender, task) = {
            let Some(handle) = self.actors.get_mut(key) else {
                return;
            };
            if handle.recovering {
                return;
            }
            handle.state = ActorLifecycle::SuspectedDead;
            let first = handle.latest_reported.max(1);
            let last = handle.latest_sent.max(first);
            let range = (handle.latest_sent > 0).then_some((first, last));
            handle.recovering = true;
            (
                handle.generation,
                handle.context.clone(),
                range,
                handle.sender.len(),
                handle.sender.clone(),
                handle.task.take(),
            )
        };
        self.retire_outbound(key, generation);
        let reason = format!(
            "{reason}; key={key:?} generation={generation} queued={queued} range={range:?}"
        );
        let reporter = self.reporter.clone();
        let stop_factory = self.stop_factory.clone();
        let control = self.control.clone();
        let task_key = key.clone();
        let recovery = smol::spawn(Compat::new(async move {
            let mut task = task;
            let result: Result<()> = async {
                reporter(task_key.clone(), generation, reason, range).await?;
                sender.close();
                (stop_factory)(context).await;
                if let Some(actor_task) = task.take() {
                    reap_task(actor_task).await;
                }
                Ok(())
            }
            .await;
            if let Err(error) = control
                .send(RouterControl::RecoveryFinished {
                    key: task_key,
                    generation,
                    result,
                    task,
                })
                .await
            {
                warn!("cannot report recovery result to router: error={error}");
            }
        }));
        self.recoveries.push(RetiringTask {
            key: key.clone(),
            generation,
            task: recovery,
        });
    }

    pub(super) async fn finish_recovery(
        &mut self,
        key: ConversationKey,
        generation: u64,
        result: Result<()>,
        mut task: Option<smol::Task<()>>,
    ) {
        if let Some(index) = self
            .recoveries
            .iter()
            .position(|recovery| recovery.key == key && recovery.generation == generation)
        {
            let recovery = self.recoveries.remove(index);
            reap_task(recovery.task).await;
        }
        match result {
            Ok(()) => {
                if self.actors.get(&key).map(|handle| handle.generation) != Some(generation) {
                    return;
                }
                let handle = self.actors.remove(&key).expect("recovered actor");
                for pending in handle.pending {
                    if let Err(error) =
                        self.route_update_pending(key.clone(), pending.payload, pending.ack)
                    {
                        warn!(
                            "cannot route queued update after recovery: key={key:?} error={error}"
                        );
                    }
                }
            }
            Err(error) => {
                warn!(
                    "cannot report actor failure; preserving actor and queue: key={key:?} generation={generation} error={error}"
                );
                let mut pending = Vec::new();
                let mut replace = false;
                if let Some(handle) = self.actors.get_mut(&key)
                    && handle.generation == generation
                {
                    if let Some(terminal) = handle.terminal.take() {
                        let detail = match terminal {
                            ActorStatus::Exited { seq, .. } => format!("exited at seq={seq}"),
                            ActorStatus::Failed { seq, error, .. } => {
                                format!("failed at seq={seq}: {error}")
                            }
                            other => format!("{other:?}"),
                        };
                        warn!(
                            "actor became terminal during failed recovery; replacing actor: key={key:?} generation={generation} error={error} actor={detail}"
                        );
                        replace = true;
                    } else {
                        handle.recovering = false;
                        handle.task = task.take();
                        pending = std::mem::take(&mut handle.pending);
                    }
                } else if let Some(actor_task) = task.take() {
                    reap_task(actor_task).await;
                }
                if replace {
                    if let Some(handle) = self.actors.remove(&key) {
                        pending = handle.pending;
                        if let Some(actor_task) = handle.task {
                            reap_task(actor_task).await;
                        }
                    }
                    if let Some(actor_task) = task.take() {
                        reap_task(actor_task).await;
                    }
                }
                for pending in pending {
                    if let Err(error) =
                        self.route_update_pending(key.clone(), pending.payload, pending.ack)
                    {
                        warn!(
                            "cannot route queued update after failed recovery: key={key:?} error={error}"
                        );
                    }
                }
            }
        }
    }
}
