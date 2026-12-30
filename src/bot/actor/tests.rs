use std::collections::VecDeque;
use std::sync::{Arc, atomic::AtomicUsize};
use std::time::{Duration, Instant};

use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::outbox::Outbox;
use crate::bot::picker::{ModelPicker, PickerCache};
use crate::bot::router::Router;
use crate::bot::state::BotChatState;
use crate::bot::tool_state::ToolStateStore;
use crate::config::TgpiConfig;
use crate::pi::registry::{SessionFactory, SessionRegistry};
use crate::pi::session::{PromptResponse, SessionInfo, SessionStats};
use crate::store::ChatStore;

use super::*;
use smol::io::{AsyncReadExt, AsyncWriteExt};
use stacked_errors::StackableErr;

pub(crate) async fn read_json_request(stream: &mut smol::net::TcpStream) -> serde_json::Value {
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

pub(crate) async fn write_json_response(
    stream: &mut smol::net::TcpStream,
    body: &str,
) -> Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes()).await.stack()
}

pub(super) async fn signaled(rx: &mpsc::Receiver<()>, wait: Duration) -> bool {
    smol::future::or(
        async { rx.recv().await.is_ok() },
        async {
            smol::Timer::after(wait).await;
            false
        },
    )
    .await
}

async fn session_removed_within(
    state: &HandlerState,
    ctx: &SessionContext,
    wait: Duration,
) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if state.sessions.get(ctx).await.is_none() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        smol::Timer::after(Duration::from_millis(1)).await;
    }
}

pub(crate) fn loopback_client(address: std::net::SocketAddr) -> tgbot::api::Client {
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
    text_message("hello")
}

fn text_message(text: &str) -> Message {
    text_message_with_id(1, text)
}

pub(super) fn text_message_with_id(message_id: i64, text: &str) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": message_id,
        "date": 1700000000,
        "chat": {"id": 10, "type": "supergroup", "title": "T"},
        "message_thread_id": 20,
        "from": {"id": 5, "is_bot": false, "first_name": "A"},
        "text": text,
    }))
    .expect("valid message")
}

fn callback_query() -> tgbot::types::CallbackQuery {
    serde_json::from_value(serde_json::json!({
        "id": "1",
        "from": {"id": 5, "is_bot": false, "first_name": "A"},
        "chat_instance": "instance",
        "data": "model:page:1",
    }))
    .expect("valid callback query")
}

fn topic_name_message(name: &str) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 3,
        "date": 1700000000,
        "chat": {"id": 10, "type": "supergroup", "title": "T"},
        "message_thread_id": 20,
        "from": {"id": 5, "is_bot": false, "first_name": "A"},
        "forum_topic_created": {"name": name, "icon_color": 7322096}
    }))
    .expect("valid topic service message")
}

fn other_message() -> Message {
    serde_json::from_str(
        r#"{"message_id":2,"date":1700000000,"chat":{"id":10,"type":"supergroup","title":"T"},"message_thread_id":20,"from":{"id":5,"is_bot":false,"first_name":"A"},"location":{"latitude":1.0,"longitude":2.0}}"#,
    )
    .expect("valid location message")
}

pub(super) fn command(command: Command) -> BotUpdate {
    BotUpdate::Command {
        message: message(),
        command,
    }
}

pub(super) fn handler_state(dir: &std::path::Path) -> HandlerState {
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
        pi_timeout_secs: 1,
        pi_compact_threshold_tokens: 0,
        status_enabled: false,
        status_update_every: 0,
        status_pin: false,
        session_retention_days: 365,
        config_source: crate::config::ConfigSource::Missing,
    });
    let store = Arc::new(ChatStore::load(dir.join("state.db")));
    HandlerState {
        sessions: SessionRegistry::new(config.clone(), store.clone()),
        chat_state: BotChatState::new(),
        http: reqwest::Client::new(),
        picker_cache: PickerCache::default(),
        tool_state: ToolStateStore::default(),
        store,
        outbox: Outbox::default(),
        bot_username: None,
        private_topics_enabled: true,
        config,
    }
}

struct DisposeSignal {
    tx: mpsc::Sender<()>,
    error: bool,
}

pub(super) struct FakeSession {
    info: SessionInfo,
    prompts: mpsc::Sender<String>,
    dispose_tx: Option<DisposeSignal>,
}

impl FakeSession {
    pub(super) fn new(info: SessionInfo, prompts: mpsc::Sender<String>) -> Self {
        Self {
            info,
            prompts,
            dispose_tx: None,
        }
    }

    fn with_dispose_signal(mut self, dispose_tx: mpsc::Sender<()>) -> Self {
        self.dispose_tx = Some(DisposeSignal {
            tx: dispose_tx,
            error: false,
        });
        self
    }

    fn with_dispose_error(mut self) -> Self {
        self.dispose_tx
            .as_mut()
            .expect("dispose signal must be installed first")
            .error = true;
        self
    }

    pub(super) fn record(&self, text: &str) {
        self.prompts.try_send(text.to_string()).ok();
    }

    pub(super) fn empty_response() -> PromptResponse {
        PromptResponse {
            text: String::new(),
            tool_calls: Vec::new(),
        }
    }

    fn submit_gated(&self, text: &str, gate: &PromptGate) -> bool {
        let _guard = gate.lock();
        if !gate.try_submit() {
            return false;
        }
        self.record(text);
        true
    }
}

#[async_trait::async_trait]
impl PiSession for FakeSession {
    fn info(&self) -> SessionInfo {
        self.info.clone()
    }

    async fn selected_model(&self) -> Option<String> {
        None
    }

    async fn stats(&self) -> SessionStats {
        SessionStats {
            session_id: self.info.session_id.clone(),
            total_messages: 0,
            tokens_in: 0,
            tokens_out: 0,
            cost: 0.0,
        }
    }

    async fn prompt(&self, text: &str) -> Result<PromptResponse> {
        self.record(text);
        Ok(Self::empty_response())
    }

    async fn prompt_with_images(
        &self,
        text: &str,
        _images: &[std::path::PathBuf],
    ) -> Result<PromptResponse> {
        self.record(text);
        Ok(Self::empty_response())
    }

    async fn prompt_streaming(
        &self,
        text: &str,
        _tx: mpsc::Sender<crate::pi::session::PiEvent>,
    ) -> Result<PromptResponse> {
        self.record(text);
        Ok(Self::empty_response())
    }

    async fn prompt_gated(
        &self,
        text: &str,
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        self.submit_gated(text, gate);
        Ok(Self::empty_response())
    }

    async fn prompt_with_images_gated(
        &self,
        text: &str,
        _images: &[std::path::PathBuf],
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        self.submit_gated(text, gate);
        Ok(Self::empty_response())
    }

    async fn prompt_streaming_gated(
        &self,
        text: &str,
        _tx: mpsc::Sender<crate::pi::session::PiEvent>,
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        self.submit_gated(text, gate);
        Ok(Self::empty_response())
    }

    async fn steer(&self, _text: &str, _images: &[std::path::PathBuf]) -> Result<()> {
        Ok(())
    }

    async fn is_running(&self) -> Result<bool> {
        Ok(false)
    }

    async fn abort(&self) -> Result<()> {
        Ok(())
    }

    async fn set_model(&self, _model: &str) -> Result<()> {
        Ok(())
    }

    async fn dispose(&self) -> Result<()> {
        if let Some(signal) = &self.dispose_tx {
            signal.tx.try_send(()).ok();
            if signal.error {
                return Err(crate::error::pi_process("dispose failed".to_string()));
            }
        }
        Ok(())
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
        assert!(replacement.picker_cache.get(10, 99).await.is_some());
        state.picker_cache.remove(10, 99).await;
        assert!(replacement.picker_cache.get(10, 99).await.is_none());
        let key = "10::20".to_string();
        state.chat_state.begin_search_reply(&key).await;

        assert!(replacement.chat_state.has_search_reply(&key).await);
    });
}

#[test]
fn actor_loop_processes_a_routed_update() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = handler_state(dir.path());
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: 20,
    };
    let chat_key = chat_key(&key);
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
fn cleanup_typing_and_help_keep_lane_order_without_blocking_requests() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let chat_key = chat_key(&key);
        let (prompt_tx, _prompt_rx) = mpsc::bounded(10);
        let session_path = dir.path().join("session.jsonl");
        let factory_prompts = prompt_tx.clone();
        let factory_path = session_path.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, _bootstrap| {
            let prompts = factory_prompts.clone();
            let session_path = factory_path.clone();
            Box::pin(async move {
                let session = FakeSession {
                    info: SessionInfo {
                        session_id: ctx.to_string(),
                        session_path,
                        workspace: config.workspace.clone(),
                        model: None,
                        session_name: None,
                    },
                    prompts,
                    dispose_tx: None,
                };
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        let mut state = handler_state(dir.path());
        state.sessions =
            SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);
        state.chat_state.track_reaction(&chat_key, 10, 2).await;

        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let bot = loopback_client(address);
        let (clear_seen_tx, clear_seen_rx) = mpsc::bounded(1);
        let (release_clear_tx, release_clear_rx) = mpsc::bounded(1);
        let (typing_seen_tx, typing_seen_rx) = mpsc::bounded(1);
        let (release_typing_tx, release_typing_rx) = mpsc::bounded(1);
        let (help_seen_tx, help_seen_rx) = mpsc::bounded(1);
        let server = smol::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let clear_seen = clear_seen_tx.clone();
                let release_clear = release_clear_rx.clone();
                let typing_seen = typing_seen_tx.clone();
                let release_typing = release_typing_rx.clone();
                let help_seen = help_seen_tx.clone();
                smol::spawn(async move {
                    let request = read_json_request(&mut stream).await;
                    if request["reaction"]
                        .as_array()
                        .is_some_and(|reaction| reaction.is_empty())
                    {
                        let _ = clear_seen.try_send(());
                        let _ = release_clear.recv().await;
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":true}"#,
                        )
                        .await;
                    } else if request.get("reaction").is_some() {
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":true}"#,
                        )
                        .await;
                    } else if request["action"] == "typing" {
                        let _ = typing_seen.try_send(());
                        let _ = release_typing.recv().await;
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":true}"#,
                        )
                        .await;
                    } else if request["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("General:"))
                    {
                        let _ = help_seen.try_send(());
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                        )
                        .await;
                    } else if request.get("text").is_some() {
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                        )
                        .await;
                    } else {
                        panic!("unexpected Telegram request: {request}");
                    }
                })
                .detach();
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
            .update(key.clone(), BotUpdate::Other(other_message()))
            .await
            .expect("route previous work");
        assert!(
            signaled(&clear_seen_rx, Duration::from_secs(1)).await,
            "previous cleanup did not start"
        );

        handle
            .update(key.clone(), BotUpdate::Text(text_message("next")))
            .await
            .expect("route next work");
        let early_typing = signaled(&typing_seen_rx, Duration::from_millis(150)).await;
        assert!(
            !early_typing,
            "typing overtook the cleanup reaction in the cosmetic lane"
        );

        handle
            .update(key.clone(), command(Command::Help))
            .await
            .expect("route help");
        assert!(
            signaled(&help_seen_rx, Duration::from_secs(1)).await,
            "functional help waited behind the blocked cosmetic lane"
        );

        release_clear_tx.send(()).await.ok();
        assert!(
            signaled(&typing_seen_rx, Duration::from_secs(1)).await,
            "typing did not run after cleanup"
        );
        release_typing_tx.try_send(()).ok();
        router.shutdown().await;
        server.cancel().await;
    }));
}

#[test]
fn abort_before_session_creation_cancels_prompt_after_cleanup() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let ctx = session_context(&key);
        let (prompt_tx, prompt_rx) = mpsc::bounded(10);
        let (factory_entered_tx, factory_entered_rx) = mpsc::bounded(1);
        let (release_factory_tx, release_factory_rx) = mpsc::bounded(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = calls.clone();
        let factory_prompts = prompt_tx.clone();
        let session_path = dir.path().join("session.jsonl");
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, _bootstrap| {
            let calls = factory_calls.clone();
            let entered = factory_entered_tx.clone();
            let release = release_factory_rx.clone();
            let prompts = factory_prompts.clone();
            let session_path = session_path.clone();
            Box::pin(async move {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    entered.send(()).await.ok();
                    release.recv().await.ok();
                }
                let session = FakeSession {
                    info: SessionInfo {
                        session_id: ctx.to_string(),
                        session_path,
                        workspace: config.workspace.clone(),
                        model: None,
                        session_name: None,
                    },
                    prompts,
                    dispose_tx: None,
                };
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        let mut state = handler_state(dir.path());
        state.sessions =
            SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);

        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let bot = loopback_client(address);
        let (abort_seen_tx, abort_seen_rx) = mpsc::bounded(1);
        let (cleanup_seen_tx, cleanup_seen_rx) = mpsc::bounded(2);
        let server = smol::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let request = read_json_request(&mut stream).await;
                if request["text"] == "🛑 Aborted." {
                    let _ = write_json_response(
                        &mut stream,
                        r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                    )
                    .await;
                    abort_seen_tx.send(()).await.ok();
                } else if request.get("reaction").is_some() {
                    if request["reaction"] == serde_json::json!([]) {
                        cleanup_seen_tx.send(()).await.ok();
                    }
                    let _ = write_json_response(&mut stream, r#"{"ok":true,"result":true}"#).await;
                } else if request.get("action").is_some() {
                    let _ = write_json_response(&mut stream, r#"{"ok":true,"result":true}"#).await;
                } else if request.get("text").is_some() {
                    let _ = write_json_response(
                        &mut stream,
                        r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                    )
                    .await;
                } else {
                    panic!("unexpected Telegram request: {request}");
                }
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
            .update(key.clone(), BotUpdate::Text(text_message("cancel me")))
            .await
            .expect("route first prompt");
        assert!(
            signaled(&factory_entered_rx, Duration::from_secs(1)).await,
            "session creation did not start"
        );
        assert!(state.sessions.get(&ctx).await.is_none());

        handle
            .update(key.clone(), command(Command::Abort))
            .await
            .expect("route abort");
        assert!(
            signaled(&abort_seen_rx, Duration::from_secs(1)).await,
            "abort was not acknowledged"
        );
        release_factory_tx.send(()).await.ok();
        let canceled_prompt = smol::future::or(
            async { prompt_rx.recv().await.ok() },
            async {
                smol::Timer::after(Duration::from_millis(200)).await;
                None
            },
        )
        .await;

        handle
            .update(key.clone(), BotUpdate::Text(text_message("next")))
            .await
            .expect("route next prompt");
        let next_prompt = smol::future::or(
            async { prompt_rx.recv().await.ok() },
            async {
                smol::Timer::after(Duration::from_secs(1)).await;
                None
            },
        )
        .await;
        for _ in 0..2 {
            assert!(
                signaled(&cleanup_seen_rx, Duration::from_secs(1)).await,
                "work cleanup did not finish"
            );
        }
        router.shutdown().await;
        server.cancel().await;

        assert!(
            canceled_prompt.is_none(),
            "cancelled prompt was submitted: {canceled_prompt:?}"
        );
        assert_eq!(next_prompt.as_deref(), Some("next"));
    }));
}

#[test]
fn blocked_typing_does_not_delay_prompt_submission() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let ctx = session_context(&key);
        let (prompt_tx, prompt_rx) = mpsc::bounded(10);
        let session_path = dir.path().join("session.jsonl");
        let factory_prompts = prompt_tx.clone();
        let factory_path = session_path.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, _bootstrap| {
            let prompts = factory_prompts.clone();
            let session_path = factory_path.clone();
            Box::pin(async move {
                let session = FakeSession {
                    info: SessionInfo {
                        session_id: ctx.to_string(),
                        session_path,
                        workspace: config.workspace.clone(),
                        model: None,
                        session_name: None,
                    },
                    prompts,
                    dispose_tx: None,
                };
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        let mut state = handler_state(dir.path());
        state.sessions =
            SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);
        state
            .sessions
            .get_or_create(&ctx)
            .await
            .expect("seed idle session");

        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let bot = loopback_client(address);
        let (typing_started_tx, typing_started_rx) = mpsc::bounded(1);
        let (release_typing_tx, release_typing_rx) = mpsc::bounded(1);
        let server = smol::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let typing_started = typing_started_tx.clone();
                let release_typing = release_typing_rx.clone();
                smol::spawn(async move {
                    let request = read_json_request(&mut stream).await;
                    if request["action"] == "typing" {
                        let _ = typing_started.try_send(());
                        let _ = release_typing.recv().await;
                        let _ =
                            write_json_response(&mut stream, r#"{"ok":true,"result":true}"#).await;
                    } else if request.get("reaction").is_some() {
                        let _ =
                            write_json_response(&mut stream, r#"{"ok":true,"result":true}"#).await;
                    } else if request.get("text").is_some() {
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                        )
                        .await;
                    } else {
                        panic!("unexpected Telegram request: {request}");
                    }
                })
                .detach();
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
            .update(
                key.clone(),
                BotUpdate::Text(text_message_with_id(1, "prompt while typing blocked")),
            )
            .await
            .expect("route prompt");
        assert!(
            signaled(&typing_started_rx, Duration::from_secs(1)).await,
            "typing did not start"
        );
        let submitted = smol::future::or(
            async { prompt_rx.recv().await.ok() },
            async {
                smol::Timer::after(Duration::from_millis(300)).await;
                None
            },
        )
        .await;
        assert_eq!(
            submitted.as_deref(),
            Some("prompt while typing blocked"),
            "blocked typing delayed prompt submission"
        );
        release_typing_tx.try_send(()).ok();
        router.shutdown().await;
        server.cancel().await;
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
        message_thread_id: 20,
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
        message_thread_id: 20,
    };
    assert_eq!(
        session_context(&key),
        SessionContext {
            chat_id: 10,
            message_thread_id: 20,
        }
    );
    assert_eq!(chat_key(&key), "10::20");
}

#[test]
fn initialize_session_creates_fresh_session_in_actor_context() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        // Initialization posts the confirmation and then the pinned status message, so
        // the loopback server has to answer twice.
        state.config = Arc::new(crate::config::TgpiConfig {
            status_enabled: true,
            ..(*state.config).clone()
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = calls.clone();
        let session_path = dir.path().join("fresh.jsonl");
        let factory_path = session_path.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, bootstrap| {
            let calls = factory_calls.clone();
            let session_path = factory_path.clone();
            Box::pin(async move {
                assert!(bootstrap.is_none(), "/new must not consume bootstrap");
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (prompt_tx, _prompt_rx) = mpsc::bounded(1);
                let session = FakeSession::new(
                    SessionInfo {
                        session_id: "fresh".to_string(),
                        session_path,
                        workspace: config.workspace.clone(),
                        model: None,
                        session_name: None,
                    },
                    prompt_tx,
                );
                let _ = ctx;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        state.sessions =
            SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);

        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let server = smol::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept confirmation");
            let request = read_json_request(&mut stream).await;
            write_json_response(
                &mut stream,
                r#"{"ok":true,"result":{"message_id":1,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"},"text":"ok"}}"#,
            )
            .await
            .expect("write confirmation");
            let (mut stream, _) = listener.accept().await.expect("accept status post");
            let status_request = read_json_request(&mut stream).await;
            write_json_response(
                &mut stream,
                r#"{"ok":true,"result":{"message_id":2,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"},"text":"ok"}}"#,
            )
            .await
            .expect("write status post");
            (request, status_request)
        });
        let bot = loopback_client(address);
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };

        dispatch_work(
            &bot,
            &state,
            &key,
            BotUpdate::InitializeSession,
            Arc::new(PromptGate::new()),
        )
        .await
        .expect("initialize fresh session");

        let (request, status_request) = server.await;
        assert_eq!(request["message_thread_id"], 20);
        assert!(
            request["text"]
                .as_str()
                .expect("confirmation text")
                .contains("New session created"),
            "{request}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            status_request["text"]
                .as_str()
                .expect("status text")
                .starts_with("💤 "),
            "a fresh session must start idle: {status_request}"
        );
        let stored = state
            .store
            .get("10::20")
            .await
            .expect("read chat")
            .and_then(|chat| chat.session_path);
        assert_eq!(stored, Some(session_path));
    }));
}

fn session_factory_with_dispose_signal(
    dir: &std::path::Path,
    dispose_tx: mpsc::Sender<()>,
) -> Arc<SessionFactory> {
    let calls = Arc::new(AtomicUsize::new(0));
    let session_path = dir.join("owned.jsonl");
    Arc::new(move |config, ctx, _bootstrap| {
        let calls = calls.clone();
        let dispose_tx = dispose_tx.clone();
        let session_path = session_path.clone();
        Box::pin(async move {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::fs::write(&session_path, "").expect("write owned session");
            let (prompt_tx, _prompt_rx) = mpsc::bounded(1);
            let session = FakeSession::new(
                SessionInfo {
                    session_id: format!("owned-{call}"),
                    session_path,
                    workspace: config.workspace.clone(),
                    model: None,
                    session_name: None,
                },
                prompt_tx,
            )
            .with_dispose_signal(dispose_tx);
            let _ = ctx;
            Ok(Arc::new(session) as Arc<dyn PiSession>)
        })
    })
}

#[test]
fn actor_disposes_owned_session_on_idle_exit() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        let (dispose_tx, dispose_rx) = mpsc::bounded(1);
        state.sessions = SessionRegistry::with_factory(
            state.config.clone(),
            state.store.clone(),
            session_factory_with_dispose_signal(dir.path(), dispose_tx),
        );
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let ctx = session_context(&key);
        state
            .sessions
            .get_or_create(&ctx)
            .await
            .expect("seed owned session");

        let actor_state = state.clone();
        let bot = tgbot::api::Client::new("test").expect("Telegram client");
        let actor_bot = bot.clone();
        let router = Router::spawn(
            move |ctx, rx| {
                let state = actor_state.clone();
                let bot = actor_bot.clone();
                async move { run(ctx, rx, bot, state).await }
            },
            Duration::from_millis(5),
        );
        router
            .handle()
            .update(key, BotUpdate::Other(other_message()))
            .await
            .expect("route idle update");

        assert!(
            signaled(&dispose_rx, Duration::from_secs(1)).await,
            "idle actor did not dispose its session"
        );
        assert!(
            session_removed_within(&state, &ctx, Duration::from_secs(1)).await,
            "disposed session remained in the owner registry"
        );
        router.shutdown().await;
    }));
}

#[test]
fn actor_preserves_session_when_dispose_fails() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        let (dispose_tx, dispose_rx) = mpsc::bounded(1);
        let session_path = dir.path().join("owned.jsonl");
        let factory_path = session_path.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, _bootstrap| {
            let dispose_tx = dispose_tx.clone();
            let session_path = factory_path.clone();
            Box::pin(async move {
                std::fs::write(&session_path, "").expect("write owned session");
                let (prompt_tx, _prompt_rx) = mpsc::bounded(1);
                let session = FakeSession::new(
                    SessionInfo {
                        session_id: "owned".to_string(),
                        session_path,
                        workspace: config.workspace.clone(),
                        model: None,
                        session_name: None,
                    },
                    prompt_tx,
                )
                .with_dispose_signal(dispose_tx)
                .with_dispose_error();
                let _ = ctx;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        state.sessions =
            SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let ctx = session_context(&key);
        state
            .sessions
            .get_or_create(&ctx)
            .await
            .expect("seed owned session");

        let actor_state = state.clone();
        let bot = tgbot::api::Client::new("test").expect("Telegram client");
        let actor_bot = bot.clone();
        let router = Router::spawn(
            move |ctx, rx| {
                let state = actor_state.clone();
                let bot = actor_bot.clone();
                async move { run(ctx, rx, bot, state).await }
            },
            Duration::from_millis(5),
        );
        router
            .handle()
            .update(key, BotUpdate::Other(other_message()))
            .await
            .expect("route idle update");

        assert!(
            signaled(&dispose_rx, Duration::from_secs(1)).await,
            "dispose was not attempted"
        );
        assert!(
            state.sessions.get(&ctx).await.is_some(),
            "failed dispose must retain the owner for retry"
        );
        router.shutdown().await;
    }));
}

#[test]
fn session_startup_skips_control_updates_that_do_not_need_a_session() {
    assert_eq!(session_startup(&command(Command::Help)), SessionStartup::Skip);
    assert_eq!(session_startup(&command(Command::Abort)), SessionStartup::Skip);
    assert_eq!(session_startup(&command(Command::Clear)), SessionStartup::Skip);
    assert_eq!(
        session_startup(&BotUpdate::Other(other_message())),
        SessionStartup::Skip
    );
    assert_eq!(
        session_startup(&BotUpdate::Text(message())),
        SessionStartup::Restore
    );
    assert_eq!(
        session_startup(&BotUpdate::Text(other_message())),
        SessionStartup::Skip
    );
    assert_eq!(
        session_startup(&command(Command::Model)),
        SessionStartup::Restore
    );
    // A picker callback has to answer expiry and validation without a session.
    assert_eq!(
        session_startup(&BotUpdate::Callback(callback_query())),
        SessionStartup::Skip
    );
    assert_eq!(
        session_startup(&BotUpdate::InitializeSession),
        SessionStartup::FreshIfUnbound
    );
    assert_eq!(
        session_startup(&BotUpdate::TopicName(topic_name_message("Topic"))),
        SessionStartup::FreshIfUnbound
    );
}

#[test]
fn topic_name_initializes_a_fresh_session_only_when_unbound() {
    smol::block_on(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = calls.clone();
        let session_path = dir.path().join("fresh-topic.jsonl");
        let factory_path = session_path.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, bootstrap| {
            let calls = factory_calls.clone();
            let session_path = factory_path.clone();
            Box::pin(async move {
                assert!(bootstrap.is_none());
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::fs::write(&session_path, "").expect("write fresh topic session");
                let (prompt_tx, _prompt_rx) = mpsc::bounded(1);
                let session = FakeSession::new(
                    SessionInfo {
                        session_id: "fresh-topic".to_string(),
                        session_path,
                        workspace: config.workspace.clone(),
                        model: None,
                        session_name: None,
                    },
                    prompt_tx,
                );
                let _ = ctx;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        state.sessions =
            SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let bot = tgbot::api::Client::new("test").expect("Telegram client");

        dispatch_work(
            &bot,
            &state,
            &key,
            BotUpdate::TopicName(topic_name_message("Fresh topic")),
            Arc::new(PromptGate::new()),
        )
        .await
        .expect("initialize topic from service message");

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let stored = state
            .store
            .get("10::20")
            .await
            .expect("read chat")
            .expect("topic state");
        assert_eq!(stored.topic_name.as_deref(), Some("Fresh topic"));
        assert_eq!(stored.session_path, Some(session_path));
    });
}

#[test]
fn topic_name_restores_an_existing_binding() {
    smol::block_on(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        let existing = dir.path().join("existing.jsonl");
        std::fs::write(&existing, "").expect("write existing session");
        state
            .store
            .update("10::20", |chat| {
                chat.session_path = Some(existing.clone());
            })
            .await
            .expect("seed existing binding");
        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = calls.clone();
        let factory_path = existing.clone();
        let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, bootstrap| {
            let calls = factory_calls.clone();
            let session_path = factory_path.clone();
            Box::pin(async move {
                assert_eq!(bootstrap, Some(session_path.clone()));
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (prompt_tx, _prompt_rx) = mpsc::bounded(1);
                let session = FakeSession::new(
                    SessionInfo {
                        session_id: "existing".to_string(),
                        session_path,
                        workspace: config.workspace.clone(),
                        model: None,
                        session_name: None,
                    },
                    prompt_tx,
                );
                let _ = ctx;
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            })
        });
        state.sessions =
            SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let bot = tgbot::api::Client::new("test").expect("Telegram client");

        dispatch_work(
            &bot,
            &state,
            &key,
            BotUpdate::TopicName(topic_name_message("Existing topic")),
            Arc::new(PromptGate::new()),
        )
        .await
        .expect("restore existing topic");

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    });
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
        RunningAction::Queue
    );
    assert_eq!(
        running_action(&command(Command::Clear), WorkKind::Prompt, false, false, true),
        RunningAction::BusyClear
    );
    assert_eq!(
        running_action(&command(Command::Retry), WorkKind::Prompt, false, false, true),
        RunningAction::BusyRetry
    );
}

#[test]
fn fresh_startup_read_failure_is_reported_and_propagated() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = handler_state(dir.path());
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let server = smol::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept error message");
            let request = read_json_request(&mut stream).await;
            write_json_response(
                &mut stream,
                r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
            )
            .await
            .expect("write error response");
            request
        });
        let bot = loopback_client(address);
        state.store.fail_reads(true);
        let result = ensure_session(&bot, &state, &key, &BotUpdate::InitializeSession).await;
        state.store.fail_reads(false);
        let error = result.expect_err("read failure must propagate");
        assert!(error.to_string().contains("injected"), "{error}");
        let request = server.await;
        let text = request["text"].as_str().expect("error message text");
        assert!(
            text.starts_with("<pre>❌ Session error:") && text.contains("injected"),
            "fresh startup read failure was not reported to the chat: {text}"
        );
    }));
}

#[test]
fn delayed_status_work_preserves_the_current_session_binding() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        state.config = Arc::new(crate::config::TgpiConfig {
            status_enabled: true,
            ..(*state.config).clone()
        });
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let chat_key = chat_key(&key);
        let current = dir.path().join("current.jsonl");
        let stale = dir.path().join("stale.jsonl");
        state
            .store
            .update(&chat_key, |chat| {
                chat.session_path = Some(current.clone());
                chat.status_message_id = Some(5);
            })
            .await
            .expect("seed binding");

        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let server = smol::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("status request");
                requests.push(read_json_request(&mut stream).await);
                write_json_response(
                    &mut stream,
                    r#"{"ok":true,"result":{"message_id":9,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                )
                .await
                .expect("status response");
            }
            requests
        });
        let bot = loopback_client(address);

        crate::bot::status::ensure_local(
            crate::bot::status::StatusTarget {
                bot: &bot,
                config: &state.config,
                store: &state.store,
                key: &chat_key,
                chat: 10,
                thread: Some(20),
                session_path: &stale,
            },
            false,
        )
        .await;
        let stored = state
            .store
            .get(&chat_key)
            .await
            .expect("read chat")
            .expect("chat state");
        assert_eq!(
            stored.session_path,
            Some(current.clone()),
            "delayed status refresh replaced the current binding"
        );

        crate::bot::status::reset_local(crate::bot::status::StatusTarget {
            bot: &bot,
            config: &state.config,
            store: &state.store,
            key: &chat_key,
            chat: 10,
            thread: Some(20),
            session_path: &stale,
        })
        .await;
        let stored = state
            .store
            .get(&chat_key)
            .await
            .expect("read chat")
            .expect("chat state");
        assert_eq!(
            stored.session_path,
            Some(current),
            "delayed status reset replaced the current binding"
        );
        assert_eq!(stored.status_message_id, Some(9));
        let requests = server.await;
        assert_eq!(requests.len(), 2);
    }));
}

#[test]
fn stale_status_refresh_does_not_edit_the_new_session_status() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        state.config = Arc::new(crate::config::TgpiConfig {
            status_enabled: true,
            ..(*state.config).clone()
        });
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let chat_key = chat_key(&key);
        let stale = dir.path().join("aaaa1111.jsonl");
        let current = dir.path().join("bbbb2222.jsonl");
        state
            .store
            .update(&chat_key, |chat| {
                chat.session_path = Some(current.clone());
                chat.status_message_id = Some(7);
            })
            .await
            .expect("seed binding");

        let listener = smol::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let server = smol::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("status edit");
            let request = read_json_request(&mut stream).await;
            write_json_response(
                &mut stream,
                r#"{"ok":true,"result":{"message_id":7,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
            )
            .await
            .expect("status response");
            request
        });
        let bot = loopback_client(address);

        for path in [&stale, &current] {
            crate::bot::status::refresh_local(
                crate::bot::status::StatusTarget {
                    bot: &bot,
                    config: &state.config,
                    store: &state.store,
                    key: &chat_key,
                    chat: 10,
                    thread: Some(20),
                    session_path: path,
                },
                false,
            )
            .await;
        }

        let request = server.await;
        let text = request["text"].as_str().expect("status text");
        assert!(
            text.contains("bbbb2222") && !text.contains("aaaa1111"),
            "stale refresh edited the new session's status: {text}"
        );
    }));
}
