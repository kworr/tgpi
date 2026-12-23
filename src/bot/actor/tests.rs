use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::picker::{ModelPicker, PickerCache};
use crate::bot::router::Router;
use crate::bot::state::BotChatState;
use crate::bot::tool_state::ToolStateStore;
use crate::config::TgpiConfig;
use crate::pi::registry::SessionRegistry;
use crate::store::ChatStore;

use super::*;
use smol::io::{AsyncReadExt, AsyncWriteExt};

async fn read_json_request(stream: &mut smol::net::TcpStream) -> serde_json::Value {
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    let header_end = loop {
        let read = stream.read(&mut buffer).await.expect("read request");
        assert!(read > 0, "connection closed before request headers");
        request.extend_from_slice(&buffer[..read]);
        if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("content length"))
        })
        .expect("request content length");
    while request.len() < header_end + content_length {
        let read = stream.read(&mut buffer).await.expect("read request body");
        assert!(read > 0, "connection closed before request body");
        request.extend_from_slice(&buffer[..read]);
    }
    serde_json::from_slice(&request[header_end..header_end + content_length])
        .expect("request JSON")
}

async fn write_json_response(
    stream: &mut smol::net::TcpStream,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes()).await
}

async fn signaled(rx: &mpsc::Receiver<()>, wait: Duration) -> bool {
    smol::future::or(
        async { rx.recv().await.is_ok() },
        async {
            smol::Timer::after(wait).await;
            false
        },
    )
    .await
}

fn loopback_client(address: std::net::SocketAddr) -> tgbot::api::Client {
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client");
    tgbot::api::Client::with_http_client(http, "test")
        .with_host(format!("http://{address}"))
        .with_max_retries(0)
}

fn message() -> Message {
    serde_json::from_str(
        r#"{"message_id":1,"date":1700000000,"chat":{"id":10,"type":"supergroup","title":"T"},"message_thread_id":20,"from":{"id":5,"is_bot":false,"first_name":"A"},"text":"hello"}"#,
    )
    .expect("valid message")
}

fn other_message() -> Message {
    serde_json::from_str(
        r#"{"message_id":2,"date":1700000000,"chat":{"id":10,"type":"supergroup","title":"T"},"message_thread_id":20,"from":{"id":5,"is_bot":false,"first_name":"A"},"location":{"latitude":1.0,"longitude":2.0}}"#,
    )
    .expect("valid location message")
}

fn command(command: Command) -> BotUpdate {
    BotUpdate::Command {
        message: message(),
        command,
    }
}

fn handler_state(dir: &std::path::Path) -> HandlerState {
    let config = Arc::new(TgpiConfig {
        telegram_bot_token: "test".to_string(),
        telegram_allowed_user_ids: vec![5],
        workspace: dir.to_path_buf(),
        proxy: None,
        log_level: String::new(),
        tool_verbosity: Default::default(),
        openai_api_key: None,
        sherpa_onnx_model_dir: None,
        sherpa_onnx_num_threads: 1,
        pi_session_path: None,
        pi_model: None,
        pi_timeout_secs: 1,
        status_enabled: false,
        status_update_every: 0,
        status_pin: false,
        config_source: crate::config::ConfigSource::Missing,
    });
    let store = Arc::new(ChatStore::load(dir.join("state.toml")));
    HandlerState {
        sessions: SessionRegistry::new(config.clone(), store.clone()),
        chat_state: BotChatState::new(),
        http: reqwest::Client::new(),
        picker_cache: PickerCache::default(),
        tool_state: ToolStateStore::default(),
        store,
        bot_username: None,
        config,
    }
}

#[test]
fn handler_state_clones_share_picker_and_search_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = handler_state(dir.path());
    let replacement = state.clone();

    smol::block_on(async {
        state
            .picker_cache
            .insert(10, 99, Some(20), ModelPicker::default())
            .await;
        state.picker_cache.retire(10, 99, Some(20)).await;
        let key = "10::20".to_string();
        state.chat_state.begin_search_reply(&key).await;

        assert!(
            replacement
                .picker_cache
                .get(10, 99)
                .await
                .is_some_and(|picker| picker.retired)
        );
        assert!(replacement.chat_state.has_search_reply(&key).await);
    });
}

#[test]
fn actor_loop_processes_a_routed_update() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = handler_state(dir.path());
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: Some(20),
    };
    let chat_key = chat_key(&key).expect("chat key");
    let bot = tgbot::api::Client::new("test").expect("Telegram client");
    let actor_state = state.clone();
    let actor_bot = bot.clone();
    let router: Router<BotUpdate> = Router::spawn(
        move |ctx, rx| {
            let state = actor_state.clone();
            let bot = actor_bot.clone();
            async move { run(ctx, rx, bot, state).await }
        },
        Duration::from_millis(5),
    );

    smol::block_on(async {
        state
            .chat_state
            .begin_search_reply(&chat_key)
            .await;
        router
            .handle()
            .update(key, BotUpdate::Other(other_message()))
            .await
            .expect("route location update");
        let deadline = Instant::now() + Duration::from_millis(500);
        while state.chat_state.has_search_reply(&chat_key).await
            && Instant::now() < deadline
        {
            smol::Timer::after(Duration::from_millis(1)).await;
        }
        assert!(
            !state.chat_state.has_search_reply(&chat_key).await,
            "actor did not cancel the search wait"
        );
        router.shutdown().await;
    });
}

#[test]
fn abort_keeps_previous_cleanup_before_next_work() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = handler_state(dir.path());
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: Some(20),
        };
        let chat_key = chat_key(&key).expect("chat key");
        state.chat_state.track_reaction(&chat_key, 10, 2).await;

        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let bot = loopback_client(address);
        let (clear_seen_tx, clear_seen_rx) = mpsc::bounded(1);
        let (release_clear_tx, release_clear_rx) = mpsc::bounded(1);
        let (abort_seen_tx, abort_seen_rx) = mpsc::bounded(1);
        let (typing_seen_tx, typing_seen_rx) = mpsc::bounded(1);
        let (release_typing_tx, release_typing_rx) = mpsc::bounded(1);

        let mut server = smol::spawn(async move {
            let mut handlers = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let clear_seen = clear_seen_tx.clone();
                let release_clear = release_clear_rx.clone();
                let abort_seen = abort_seen_tx.clone();
                let typing_seen = typing_seen_tx.clone();
                let release_typing = release_typing_rx.clone();
                handlers.push(smol::spawn(async move {
                    let request = read_json_request(&mut stream).await;
                    if request.get("reaction").is_some() {
                        clear_seen.send(()).await.ok();
                        release_clear.recv().await.ok();
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":true}"#,
                        )
                        .await;
                    } else if request["text"] == "🛑 Aborted." {
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                        )
                        .await;
                        abort_seen.send(()).await.ok();
                    } else if request["action"] == "typing" {
                        typing_seen.send(()).await.ok();
                        release_typing.recv().await.ok();
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":true}"#,
                        )
                        .await;
                    } else {
                        panic!("unexpected Telegram request: {request}");
                    }
                }));
            }
            for handler in handlers {
                handler.await;
            }
        });

        let actor_state = state.clone();
        let actor_bot = bot.clone();
        let router: Router<BotUpdate> = Router::spawn(
            move |ctx, rx| {
                let state = actor_state.clone();
                let bot = actor_bot.clone();
                async move { run(ctx, rx, bot, state).await }
            },
            Duration::from_millis(5),
        );
        let handle = router.handle();

        handle
            .update(key.clone(), BotUpdate::Text(other_message()))
            .await
            .expect("route previous work");
        assert!(
            signaled(&clear_seen_rx, Duration::from_secs(1)).await,
            "previous cleanup did not start"
        );

        handle
            .update(key.clone(), command(Command::Abort))
            .await
            .expect("route abort");
        assert!(
            signaled(&abort_seen_rx, Duration::from_secs(1)).await,
            "abort was not acknowledged"
        );

        handle
            .update(key.clone(), BotUpdate::Text(message()))
            .await
            .expect("route next work");
        let early_typing = signaled(&typing_seen_rx, Duration::from_millis(200)).await;

        release_clear_tx.send(()).await.ok();
        let typing_after_cleanup = early_typing
            || signaled(&typing_seen_rx, Duration::from_secs(1)).await;
        router.shutdown().await;
        release_typing_tx.send(()).await.ok();

        let server_finished = smol::future::or(
            async {
                (&mut server).await;
                true
            },
            async {
                smol::Timer::after(Duration::from_secs(2)).await;
                false
            },
        )
        .await;
        if !server_finished {
            server.cancel().await;
        }

        assert!(
            !early_typing,
            "next work started before previous cleanup finished"
        );
        assert!(typing_after_cleanup, "next work did not start after cleanup");
        assert!(server_finished, "loopback server did not finish");
    }));
}

#[test]
fn text_steers_only_during_an_active_rpc_prompt() {
    let text = BotUpdate::Text(message());
    assert_eq!(
        running_action(&text, WorkKind::Prompt, true, false, true),
        RunningAction::Steer
    );
    assert_eq!(
        running_action(&text, WorkKind::Prompt, true, false, false),
        RunningAction::Queue
    );
    assert_eq!(
        running_action(&text, WorkKind::Prompt, true, true, true),
        RunningAction::Queue
    );
    assert_eq!(
        running_action(&text, WorkKind::Command, true, false, true),
        RunningAction::Queue
    );
}

#[test]
fn unsupported_media_is_actor_serialized_for_search_cancellation() {
    assert_eq!(
        work_kind(&BotUpdate::Other(message())),
        WorkKind::Command
    );
}

#[test]
fn dropped_work_report_includes_generation_and_sequence_range() {
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: Some(20),
    };
    let pending = VecDeque::from([
        ActorUpdate {
            seq: 3,
            payload: BotUpdate::Text(message()),
        },
        ActorUpdate {
            seq: 4,
            payload: BotUpdate::Text(message()),
        },
    ]);

    let reason = dropped_reason(&key, 7, Some(2), &pending).expect("dropped work");
    assert!(reason.contains("generation=7"), "{reason}");
    assert!(reason.contains("running_seq=Some(2)"), "{reason}");
    assert!(reason.contains("pending_range=3..4"), "{reason}");
    assert!(reason.contains("pending_count=2"), "{reason}");
    assert!(dropped_reason(&key, 7, None, &VecDeque::new()).is_none());
}

#[test]
fn telegram_session_context_preserves_the_full_key() {
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: Some(20),
    };
    assert_eq!(
        session_context(&key),
        Some(SessionContext {
            chat_id: 10,
            message_thread_id: Some(20),
        })
    );
    assert_eq!(chat_key(&key).as_deref(), Some("10::20"));
}

#[test]
fn immediate_controls_do_not_reorder_ordinary_work() {
    let text = BotUpdate::Text(message());
    assert_eq!(
        running_action(&text, WorkKind::Prompt, false, false, true),
        RunningAction::Queue
    );
    assert_eq!(
        running_action(&command(Command::Abort), WorkKind::Prompt, false, false, true),
        RunningAction::Abort
    );
    assert_eq!(
        running_action(&command(Command::New), WorkKind::Prompt, false, false, true),
        RunningAction::BusyNew
    );
    assert_eq!(
        running_action(&command(Command::Retry), WorkKind::Prompt, false, false, true),
        RunningAction::BusyRetry
    );
}
