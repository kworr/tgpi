use std::time::Duration;

use serde_json::Value;

use super::*;

fn key() -> ConversationKey {
    ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: 20,
    }
}

async fn recv_within<T>(rx: &smol::channel::Receiver<T>) -> T {
    smol::future::or(async { rx.recv().await.ok() }, async {
        smol::Timer::after(Duration::from_millis(500)).await;
        None
    })
    .await
    .expect("channel receive timed out")
}

async fn complete_recovery<P: Send + 'static, Fut: Future<Output = ()> + Send + 'static>(
    inner: &mut RouterInner<P, Fut>,
) {
    loop {
        let control = {
            let rx = inner.control_rx.as_mut().expect("control rx");
            smol::future::or(async { rx.recv().await.ok() }, async {
                smol::Timer::after(Duration::from_millis(500)).await;
                None
            })
            .await
            .expect("recovery completion timed out")
        };
        match control {
            RouterControl::RecoveryFinished {
                key,
                generation,
                result,
                task,
            } => {
                inner.finish_recovery(key, generation, result, task).await;
                break;
            }
            RouterControl::Status(status) => inner.handle_status(status).await,
            _ => panic!("unexpected control message during recovery"),
        }
    }
}

#[test]
fn conversation_key_includes_chat_and_thread() {
    let first = key();
    let other_chat = ConversationKey::Telegram {
        chat_id: 11,
        message_thread_id: 20,
    };
    let other_thread = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: 21,
    };
    assert_ne!(first, other_chat);
    assert_ne!(first, other_thread);
}

#[test]
fn try_update_enqueue_does_not_wait_for_router_ack() {
    let inner = RouterInner::new(move |_ctx, _rx| async move {}, Duration::from_secs(60));
    let handle = RouterHandle {
        control: inner.control.clone(),
    };

    let receipt = handle
        .try_update(key(), "payload")
        .expect("enqueue without Router polling");
    drop(receipt);
}

#[test]
fn only_fresh_sleeping_retires_and_late_exit_preserves_replacement() {
    smol::block_on(async {
        let mut inner = RouterInner::new(
            move |_ctx, rx| async move { while rx.recv().await.is_ok() {} },
            Duration::from_secs(60),
        );
        let key = key();
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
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
        let deadline = Instant::now() + Duration::from_millis(500);
        while !inner.actors[&key].sender.is_empty() && Instant::now() < deadline {
            smol::Timer::after(Duration::from_millis(1)).await;
        }
        assert!(inner.actors[&key].sender.is_empty(), "actor did not drain");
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
        let exited = smol::future::or(async { Some(exited_rx.recv().await) }, async {
            smol::Timer::after(Duration::from_millis(500)).await;
            None
        })
        .await;
        assert!(exited.is_some(), "maintenance did not retire idle actor");
        router.shutdown().await;
    });
}

#[test]
fn watchdog_reports_before_stop_and_allows_replacement() {
    smol::block_on(async {
        let events = Arc::new(Mutex::new(Vec::new()));
        let report_events = events.clone();
        let stop_events = events.clone();
        let mut inner = RouterInner::new_with_recovery(
            move |ctx, rx| async move {
                let mut seq = 0;
                while let Ok(update) = rx.recv().await {
                    seq = update.seq;
                }
                ctx.exited(seq).await;
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ctx| {
                let events = stop_events.clone();
                let generation = ctx.generation;
                async move {
                    lock(&events).push(format!("stop:{generation}"));
                }
            },
            move |_key, generation, reason, range| {
                let events = report_events.clone();
                async move {
                    lock(&events).push(format!("report:{generation}:{reason}:{range:?}"));
                    Ok::<(), stacked_errors::Error>(())
                }
            },
        );
        let key = key();
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
        let first_generation = inner.actors[&key].generation;
        inner.maintenance(true).await;
        assert!(inner.actors.contains_key(&key));
        assert!(lock(&events).is_empty());

        inner.actors.get_mut(&key).expect("actor").last_status =
            Instant::now() - Duration::from_secs(120);
        inner.maintenance(true).await;
        complete_recovery(&mut inner).await;
        assert!(!inner.actors.contains_key(&key));
        {
            let events = lock(&events);
            let report = events
                .iter()
                .position(|event| event.starts_with("report:"))
                .expect("visible report");
            let stop = events
                .iter()
                .position(|event| event.starts_with("stop:"))
                .expect("actor stop");
            assert!(report < stop, "events: {events:?}");
            assert!(events[report].contains("watchdog"), "{events:?}");
            assert!(events[report].contains("(1, 1)"), "{events:?}");
        }

        inner.route_update(key.clone(), "two").expect("replacement");
        assert_ne!(inner.actors[&key].generation, first_generation);
        inner.actors.clear();
        inner.retiring.clear();
    });
}

#[test]
fn failed_report_replaces_exited_actor_and_routes_parked_updates() {
    smol::block_on(async {
        let key = key();
        let (done_tx, done_rx) = smol::channel::unbounded();
        let (release_tx, release_rx) = smol::channel::bounded(1);
        let mut inner = RouterInner::new_with_recovery(
            move |ctx, rx| {
                let done_tx = done_tx.clone();
                async move {
                    let Ok(update) = rx.recv().await else {
                        return;
                    };
                    if update.payload == "one" {
                        ctx.exited(update.seq).await;
                        done_tx.try_send(()).ok();
                        return;
                    }
                    while rx.recv().await.is_ok() {}
                }
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ctx| async move { ctx.stop() },
            move |_key, _generation, _reason, _range| {
                let release = release_rx.clone();
                async move {
                    release.recv().await.ok();
                    Err::<(), stacked_errors::Error>(crate::error::fail("outbound unavailable"))
                }
            },
        );
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
        let failed_generation = inner.actors[&key].generation;
        inner
            .recover(&key, "suspected dead".to_string())
            .await;
        let (ack, ack_rx) = smol::channel::bounded(1);
        inner
            .route_update_pending(key.clone(), "two", Some(ack))
            .expect("parked update");
        recv_within(&done_rx).await;
        release_tx.try_send(()).ok();
        complete_recovery(&mut inner).await;

        let handle = &inner.actors[&key];
        assert_ne!(handle.generation, failed_generation);
        assert_eq!(handle.latest_sent, 1);
        recv_within(&ack_rx).await.expect("parked update routed");
        inner.actors.clear();
        inner.retiring.clear();
        inner.recoveries.clear();
    });
}

#[test]
fn failed_report_keeps_actor_and_channel_open() {
    smol::block_on(async {
        let stops = Arc::new(AtomicU64::new(0));
        let stop_count = stops.clone();
        let mut inner = RouterInner::new_with_recovery(
            move |ctx, rx| async move {
                let mut seq = 0;
                while let Ok(update) = rx.recv().await {
                    seq = update.seq;
                }
                ctx.exited(seq).await;
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |_ctx| {
                let stops = stop_count.clone();
                async move {
                    stops.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |_key, _generation, _reason, _range| async move {
                Err::<(), stacked_errors::Error>(crate::error::fail("outbound unavailable"))
            },
        );
        let key = key();
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
        inner.actors.get_mut(&key).expect("actor").last_status =
            Instant::now() - Duration::from_secs(120);
        inner.maintenance(true).await;
        complete_recovery(&mut inner).await;

        let handle = &inner.actors[&key];
        assert_eq!(handle.state, ActorLifecycle::SuspectedDead);
        assert!(!handle.sender.is_closed());
        assert_eq!(stops.load(Ordering::Relaxed), 0);
        inner
            .route_update(key.clone(), "two")
            .expect("queued update");
        assert_eq!(inner.actors[&key].latest_sent, 2);
        inner.actors.clear();
        inner.retiring.clear();
    });
}

#[test]
fn slow_recovery_does_not_block_other_conversations() {
    smol::block_on(async {
        let failed_key = key();
        let other_key = ConversationKey::Telegram {
            chat_id: 11,
            message_thread_id: 20,
        };
        let (report_started_tx, report_started_rx) = smol::channel::unbounded();
        let (release_tx, release_rx) = smol::channel::bounded(1);
        let factory_failed = failed_key.clone();
        let report_failed = failed_key.clone();
        let router: Router<String> = Router::spawn_with_recovery(
            move |ctx, rx| {
                let factory_failed = factory_failed.clone();
                async move {
                    if let Ok(update) = rx.recv().await {
                        if ctx.key() == &factory_failed {
                            ctx.failed(update.seq, "boom".to_string()).await;
                        } else {
                            ctx.running(update.seq).await;
                        }
                    }
                    while rx.recv().await.is_ok() {}
                }
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ctx| async move { ctx.stop() },
            move |key, _generation, _reason, _range| {
                let started = report_started_tx.clone();
                let release = release_rx.clone();
                let report_failed = report_failed.clone();
                async move {
                    if key == report_failed {
                        started.try_send(()).ok();
                        release.recv().await.ok();
                    }
                    Ok::<(), stacked_errors::Error>(())
                }
            },
        );
        router
            .handle()
            .update(failed_key, "one".to_string())
            .await
            .expect("failed update");
        recv_within(&report_started_rx).await;
        let other = smol::future::or(
            async { Some(router.handle().update(other_key, "two".to_string()).await) },
            async {
                smol::Timer::after(Duration::from_millis(500)).await;
                None
            },
        )
        .await;
        assert!(
            matches!(other, Some(Ok(()))),
            "other conversation blocked by recovery"
        );
        release_tx.try_send(()).ok();
        router.shutdown().await;
    });
}

#[test]
fn update_during_recovery_waits_for_replacement() {
    smol::block_on(async {
        let key = key();
        let seen = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
        let actor_seen = seen.clone();
        let (report_started_tx, report_started_rx) = smol::channel::unbounded();
        let (release_tx, release_rx) = smol::channel::bounded(1);
        let router: Router<String> = Router::spawn_with_recovery(
            move |ctx: ActorContext<String>, rx: smol::channel::Receiver<ActorUpdate<String>>| {
                let seen = actor_seen.clone();
                async move {
                    let generation = ctx.generation();
                    while let Ok(update) = rx.recv().await {
                        lock(&seen).push((generation, update.payload.clone()));
                        if update.payload == "one" {
                            ctx.failed(update.seq, "boom".to_string()).await;
                        } else {
                            ctx.running(update.seq).await;
                        }
                    }
                }
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ctx| async move { ctx.stop() },
            move |_key, _generation, _reason, _range| {
                let started = report_started_tx.clone();
                let release = release_rx.clone();
                async move {
                    started.try_send(()).ok();
                    release.recv().await.ok();
                    Ok::<(), stacked_errors::Error>(())
                }
            },
        );
        router
            .handle()
            .update(key.clone(), "one".to_string())
            .await
            .expect("failed update");
        recv_within(&report_started_rx).await;
        let receipt = router
            .handle()
            .try_update(key.clone(), "two".to_string())
            .expect("enqueue during recovery");
        assert!(
            lock(&seen).iter().all(|(_, payload)| payload != "two"),
            "queued update reached failed actor"
        );
        release_tx.try_send(()).ok();
        receipt.wait().await.expect("queued update routed");
        let deadline = Instant::now() + Duration::from_secs(1);
        while !lock(&seen).iter().any(|(_, payload)| payload == "two") && Instant::now() < deadline
        {
            smol::Timer::after(Duration::from_millis(5)).await;
        }
        let seen = lock(&seen).clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0], (1, "one".to_string()));
        assert_eq!(seen[1].1, "two");
        assert_ne!(seen[1].0, 1, "update went to failed actor: {seen:?}");
        router.shutdown().await;
    });
}

#[test]
fn outgoing_barrier_fences_old_generation() {
    smol::block_on(async {
        let mut inner = RouterInner::new(
            move |ctx, rx| async move {
                let mut seq = 0;
                while let Ok(update) = rx.recv().await {
                    seq = update.seq;
                }
                ctx.exited(seq).await;
            },
            Duration::from_secs(60),
        );
        let key = key();
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
        let first_generation = inner.actors[&key].generation;
        let (old, old_result) = OutgoingAction::new(key.clone(), first_generation, async {
            Ok::<Value, stacked_errors::Error>(serde_json::json!("old"))
        });
        inner.route_outgoing(old);

        inner.actors.get_mut(&key).expect("actor").state = ActorLifecycle::Draining;
        inner.route_update(key.clone(), "two").expect("replacement");
        let second_generation = inner.actors[&key].generation;
        let (late, late_result) = OutgoingAction::new(key.clone(), first_generation, async {
            Ok::<Value, stacked_errors::Error>(serde_json::json!("late"))
        });
        let (new, new_result) = OutgoingAction::new(key.clone(), second_generation, async {
            Ok::<Value, stacked_errors::Error>(serde_json::json!("new"))
        });
        inner.route_outgoing(late);
        inner.route_outgoing(new);

        assert_eq!(
            recv_within(&old_result).await.expect("old action"),
            serde_json::json!("old")
        );
        let error = recv_within(&late_result)
            .await
            .expect_err("stale generation must fail");
        assert!(error.to_string().contains("stale generation"), "{error}");
        assert_eq!(
            recv_within(&new_result).await.expect("new action"),
            serde_json::json!("new")
        );
        inner.shutdown().await;
    });
}

#[test]
fn recovery_retires_outgoing_generation() {
    smol::block_on(async {
        let mut inner = RouterInner::new_with_recovery(
            move |ctx, rx| async move {
                let mut seq = 0;
                while let Ok(update) = rx.recv().await {
                    seq = update.seq;
                }
                ctx.exited(seq).await;
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |_ctx| async {},
            move |_key, _generation, _reason, _range| async { Ok::<(), stacked_errors::Error>(()) },
        );
        let key = key();
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
        let generation = inner.actors[&key].generation;
        inner.recover(&key, "boom".to_string()).await;
        complete_recovery(&mut inner).await;
        let (late, late_result) = OutgoingAction::new(key.clone(), generation, async {
            Ok::<Value, stacked_errors::Error>(serde_json::json!("late"))
        });
        inner.route_outgoing(late);
        let error = recv_within(&late_result)
            .await
            .expect_err("retired generation must fail");
        assert!(error.to_string().contains("stale generation"), "{error}");
        inner.shutdown().await;
    });
}

#[test]
fn public_outgoing_channel_is_independent_per_key() {
    smol::block_on(async {
        let generations = Arc::new(Mutex::new(HashMap::new()));
        let actor_generations = generations.clone();
        let router: Router<String> = Router::spawn(
            move |ctx, rx| {
                let generations = actor_generations.clone();
                async move {
                    lock(&generations).insert(ctx.key.clone(), ctx.generation);
                    let mut seq = 0;
                    while let Ok(update) = rx.recv().await {
                        seq = update.seq;
                    }
                    ctx.exited(seq).await;
                }
            },
            Duration::from_secs(60),
        );
        let first_key = key();
        let second_key = ConversationKey::Telegram {
            chat_id: 11,
            message_thread_id: 20,
        };
        router
            .handle()
            .update(first_key.clone(), "one".to_string())
            .await
            .expect("first key");
        router
            .handle()
            .update(second_key.clone(), "two".to_string())
            .await
            .expect("second key");
        let deadline = Instant::now() + Duration::from_millis(500);
        while lock(&generations).len() < 2 && Instant::now() < deadline {
            smol::Timer::after(Duration::from_millis(1)).await;
        }
        let (first_generation, second_generation) = {
            let generations = lock(&generations);
            (generations[&first_key], generations[&second_key])
        };

        let (release_tx, release_rx) = smol::channel::bounded(1);
        let (blocked, blocked_result) =
            OutgoingAction::new(first_key, first_generation, async move {
                release_rx.recv().await.ok();
                Ok::<Value, stacked_errors::Error>(serde_json::json!("first"))
            });
        let (independent, independent_result) =
            OutgoingAction::new(second_key, second_generation, async {
                Ok::<Value, stacked_errors::Error>(serde_json::json!("second"))
            });
        router
            .handle()
            .send_outgoing(blocked)
            .await
            .expect("queue blocked");
        router
            .handle()
            .send_outgoing(independent)
            .await
            .expect("queue independent");
        assert_eq!(
            recv_within(&independent_result)
                .await
                .expect("independent result"),
            serde_json::json!("second")
        );
        release_tx.try_send(()).ok();
        assert_eq!(
            recv_within(&blocked_result).await.expect("blocked result"),
            serde_json::json!("first")
        );
        router.shutdown().await;
    });
}

#[test]
fn recovery_stop_signal_releases_actor_work() {
    smol::block_on(async {
        let (started_tx, started_rx) = smol::channel::unbounded();
        let (released_tx, released_rx) = smol::channel::unbounded();
        let mut inner = RouterInner::new_with_recovery(
            move |ctx, rx| {
                let started_tx = started_tx.clone();
                let released_tx = released_tx.clone();
                async move {
                    let update = rx.recv().await.expect("actor update");
                    ctx.running(update.seq).await;
                    started_tx.try_send(()).ok();
                    let stop = ctx.clone();
                    smol::future::or(
                        async move { stop.stopped().await },
                        std::future::pending::<()>(),
                    )
                    .await;
                    released_tx.try_send(()).ok();
                    ctx.exited(update.seq).await;
                }
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ctx| async move {
                ctx.stop();
            },
            move |_key, _generation, _reason, _range| async { Ok::<(), stacked_errors::Error>(()) },
        );
        let key = key();
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
        recv_within(&started_rx).await;

        inner.recover(&key, "test stop".to_string()).await;
        complete_recovery(&mut inner).await;

        recv_within(&released_rx).await;
        assert!(!inner.actors.contains_key(&key));
        inner.shutdown().await;
    });
}

#[test]
fn handler_actions_run_without_creating_an_actor() {
    smol::block_on(async {
        let starts = Arc::new(AtomicU64::new(0));
        let actor_starts = starts.clone();
        let router: Router<String> = Router::spawn(
            move |_ctx, _rx| {
                let starts = actor_starts.clone();
                async move {
                    starts.fetch_add(1, Ordering::Relaxed);
                }
            },
            Duration::from_secs(60),
        );
        let (keyed, keyed_result) = OutgoingAction::unfenced(key(), async {
            Ok::<Value, stacked_errors::Error>(serde_json::json!("keyed"))
        });
        router
            .handle()
            .send_outgoing(keyed)
            .await
            .expect("queue keyed action");
        assert_eq!(
            recv_within(&keyed_result).await.expect("keyed result"),
            serde_json::json!("keyed")
        );

        let (global, global_result) = OutgoingAction::global(async {
            Ok::<Value, stacked_errors::Error>(serde_json::json!("global"))
        });
        router
            .handle()
            .send_outgoing(global)
            .await
            .expect("queue global action");
        assert_eq!(
            recv_within(&global_result).await.expect("global result"),
            serde_json::json!("global")
        );
        assert_eq!(starts.load(Ordering::Relaxed), 0);
        router.shutdown().await;
    });
}

#[test]
fn unfenced_action_survives_a_generation_barrier() {
    smol::block_on(async {
        let mut inner = RouterInner::new(
            move |ctx, rx| async move {
                let mut seq = 0;
                while let Ok(update) = rx.recv().await {
                    seq = update.seq;
                }
                ctx.exited(seq).await;
            },
            Duration::from_secs(60),
        );
        let key = key();
        inner
            .route_update(key.clone(), "one")
            .expect("first update");
        let first_generation = inner.actors[&key].generation;
        inner.actors.get_mut(&key).expect("actor").state = ActorLifecycle::Draining;
        inner.route_update(key.clone(), "two").expect("replacement");
        assert_ne!(inner.actors[&key].generation, first_generation);

        let (action, result) = OutgoingAction::unfenced(key, async {
            Ok::<Value, stacked_errors::Error>(serde_json::json!("handler"))
        });
        inner.route_outgoing(action);
        assert_eq!(
            recv_within(&result).await.expect("handler result"),
            serde_json::json!("handler")
        );
        inner.shutdown().await;
    });
}

#[test]
fn routing_error_reports_closed_actor_channel() {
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
        router.handle().update(key(), "first").await.ok();
        dropped_rx.recv().await.expect("receiver dropped");
        let error = router
            .handle()
            .update(key(), "payload")
            .await
            .expect_err("closed actor channel");
        assert!(
            error.to_string().contains("Actor channel closed"),
            "{error}"
        );
        router.shutdown().await;
    });
}

#[test]
fn failed_status_uses_the_latest_running_sequence() {
    smol::block_on(async {
        let key = key();
        let (report_tx, report_rx) = smol::channel::unbounded();
        let router: Router<String> = Router::spawn_with_recovery(
            move |ctx, rx| async move {
                if let Ok(update) = rx.recv().await {
                    ctx.running(2).await;
                    ctx.failed(update.seq, "boom".to_string()).await;
                }
                while rx.recv().await.is_ok() {}
            },
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ctx| async move { ctx.stop() },
            move |_key, _generation, reason, _range| {
                let report_tx = report_tx.clone();
                async move {
                    let _ = report_tx.try_send(reason);
                    Ok::<(), stacked_errors::Error>(())
                }
            },
        );
        let handle = router.handle();
        handle
            .try_update(key.clone(), "one".to_string())
            .expect("first update");
        handle
            .try_update(key.clone(), "two".to_string())
            .expect("second update");
        let reason = smol::future::or(
            async { report_rx.recv().await.ok() },
            async {
                smol::Timer::after(Duration::from_secs(5)).await;
                None
            },
        )
        .await;
        assert!(
            reason.as_deref().is_some_and(|reason| reason.starts_with("boom")),
            "stale failure status skipped immediate recovery: {reason:?}"
        );
        router.shutdown().await;
    });
}
