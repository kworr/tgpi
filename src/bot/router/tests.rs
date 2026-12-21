use std::time::Duration;

use super::*;

fn key() -> ConversationKey {
    ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: Some(20),
    }
}

async fn recv_within<T>(rx: &smol::channel::Receiver<T>) -> T {
    smol::future::or(
        async { rx.recv().await.ok() },
        async {
            smol::Timer::after(Duration::from_millis(500)).await;
            None
        },
    )
    .await
    .expect("channel receive timed out")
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
                    Ok::<(), String>(())
                }
            },
        );
        let key = key();
        inner.route_update(key.clone(), "one").expect("first update");
        let first_generation = inner.actors[&key].generation;
        inner.maintenance(true).await;
        assert!(inner.actors.contains_key(&key));
        assert!(lock(&events).is_empty());

        inner.actors.get_mut(&key).expect("actor").last_status =
            Instant::now() - Duration::from_secs(120);
        inner.maintenance(true).await;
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
                Err::<(), String>("outbound unavailable".to_string())
            },
        );
        let key = key();
        inner.route_update(key.clone(), "one").expect("first update");
        inner.actors.get_mut(&key).expect("actor").last_status =
            Instant::now() - Duration::from_secs(120);
        inner.maintenance(true).await;

        let handle = &inner.actors[&key];
        assert_eq!(handle.state, ActorLifecycle::SuspectedDead);
        assert!(!handle.sender.is_closed());
        assert_eq!(stops.load(Ordering::Relaxed), 0);
        inner.route_update(key.clone(), "two").expect("queued update");
        assert_eq!(inner.actors[&key].latest_sent, 2);
        inner.actors.clear();
        inner.retiring.clear();
    });
}

#[test]
fn panic_is_reported_and_replaced_after_confirmed_stop() {
    smol::block_on(async {
        let (report_tx, report_rx) = smol::channel::unbounded();
        let (stop_tx, stop_rx) = smol::channel::unbounded();
        let router: Router<String> = Router::spawn_with_recovery(
            move |_ctx, _rx| async move {
                panic!("boom");
            },
            Duration::from_millis(5),
            Duration::from_secs(60),
            move |_ctx| {
                let stop_tx = stop_tx.clone();
                async move {
                    stop_tx.try_send(()).ok();
                }
            },
            move |_key, generation, reason, _range| {
                let report_tx = report_tx.clone();
                async move {
                    report_tx.try_send((generation, reason)).ok();
                    Ok::<(), String>(())
                }
            },
        );
        router.handle().update(key(), "first".to_string()).await.ok();
        let (first_generation, reason) = recv_within(&report_rx).await;
        assert!(reason.contains("panicked"), "{reason}");
        assert!(reason.contains("boom"), "{reason}");
        recv_within(&stop_rx).await;

        router.handle().update(key(), "second".to_string()).await.ok();
        let (second_generation, _) = recv_within(&report_rx).await;
        assert!(second_generation > first_generation);
        recv_within(&stop_rx).await;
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
