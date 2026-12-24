use std::collections::VecDeque;
use std::sync::{Arc, atomic::AtomicUsize};
use std::time::{Duration, Instant};

use tgbot::types::Message;

use crate::bot::handler::HandlerState;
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
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes()).await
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
                return Err(crate::error::TgpiError::PiProcess(
                    "dispose failed".to_string(),
                ));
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
fn abort_keeps_previous_cleanup_before_next_work() {
    smol::block_on(async_compat::Compat::new(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut state = handler_state(dir.path());
        let (dispose_tx, _dispose_rx) = mpsc::bounded(1);
        state.sessions = SessionRegistry::with_factory(
            state.config.clone(),
            state.store.clone(),
            session_factory_with_dispose_signal(dir.path(), dispose_tx),
        );
        let key = ConversationKey::Telegram {
            chat_id: 10,
            message_thread_id: 20,
        };
        let chat_key = chat_key(&key);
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
        let (help_seen_tx, help_seen_rx) = mpsc::bounded(1);

        let mut server = smol::spawn(async move {
            let mut handlers = Vec::new();
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let clear_seen = clear_seen_tx.clone();
                let release_clear = release_clear_rx.clone();
                let abort_seen = abort_seen_tx.clone();
                let typing_seen = typing_seen_tx.clone();
                let release_typing = release_typing_rx.clone();
                let help_seen = help_seen_tx.clone();
                handlers.push(smol::spawn(async move {
                    let request = read_json_request(&mut stream).await;
                    if request["reaction"]
                        .as_array()
                        .is_some_and(|reaction| reaction.is_empty())
                    {
                        clear_seen.send(()).await.ok();
                        release_clear.recv().await.ok();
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
                    } else if request["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("General:"))
                    {
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                        )
                        .await;
                        help_seen.send(()).await.ok();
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
        release_clear_tx.send(()).await.ok();
        release_typing_tx.send(()).await.ok();
        handle
            .update(key.clone(), command(Command::Help))
            .await
            .expect("route help barrier");
        assert!(
            signaled(&help_seen_rx, Duration::from_secs(1)).await,
            "help did not run after the previous prompt"
        );
        router.shutdown().await;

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
fn abort_with_idle_session_cancels_before_prompt_submission() {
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
        let (abort_seen_tx, abort_seen_rx) = mpsc::bounded(1);
        let (cleanup_seen_tx, cleanup_seen_rx) = mpsc::bounded(1);
        let typing_calls = Arc::new(AtomicUsize::new(0));
        let server = smol::spawn(async move {
            let mut handlers = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let typing_started = typing_started_tx.clone();
                let release_typing = release_typing_rx.clone();
                let abort_seen = abort_seen_tx.clone();
                let cleanup_seen = cleanup_seen_tx.clone();
                let typing_calls = typing_calls.clone();
                handlers.push(smol::spawn(async move {
                    let request = read_json_request(&mut stream).await;
                    if request["text"] == "🛑 Aborted." {
                        let _ = write_json_response(
                            &mut stream,
                            r#"{"ok":true,"result":{"message_id":99,"date":0,"chat":{"id":10,"type":"supergroup","title":"T"}}}"#,
                        )
                        .await;
                        abort_seen.send(()).await.ok();
                    } else if request.get("action").is_some() {
                        if typing_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            typing_started.send(()).await.ok();
                            release_typing.recv().await.ok();
                        }
                        let _ =
                            write_json_response(&mut stream, r#"{"ok":true,"result":true}"#).await;
                    } else if request.get("reaction").is_some() {
                        if request["reaction"] == serde_json::json!([])
                            && request["message_id"] == 3
                        {
                            cleanup_seen.send(()).await.ok();
                        }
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
                }));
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
                BotUpdate::Text(text_message_with_id(1, "cancel idle")),
            )
            .await
            .expect("route idle-session prompt");
        assert!(
            signaled(&typing_started_rx, Duration::from_secs(1)).await,
            "typing did not start"
        );
        assert!(state.sessions.get(&ctx).await.is_some());

        handle
            .update(key.clone(), command(Command::Abort))
            .await
            .expect("route abort");
        assert!(
            signaled(&abort_seen_rx, Duration::from_secs(1)).await,
            "abort was not acknowledged"
        );
        release_typing_tx.send(()).await.ok();
        let canceled_prompt = smol::future::or(
            async { prompt_rx.recv().await.ok() },
            async {
                smol::Timer::after(Duration::from_millis(200)).await;
                None
            },
        )
        .await;

        handle
            .update(
                key.clone(),
                BotUpdate::Text(text_message_with_id(3, "next idle")),
            )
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
        assert!(
            signaled(&cleanup_seen_rx, Duration::from_secs(1)).await,
            "next work cleanup did not finish"
        );
        router.shutdown().await;
        server.cancel().await;

        assert!(
            canceled_prompt.is_none(),
            "cancelled idle-session prompt was submitted: {canceled_prompt:?}"
        );
        assert_eq!(next_prompt.as_deref(), Some("next idle"));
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
            request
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

        let request = server.await;
        assert_eq!(request["message_thread_id"], 20);
        assert!(
            request["text"]
                .as_str()
                .expect("confirmation text")
                .contains("New session created"),
            "{request}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let stored = state
            .store
            .get("10::20")
            .await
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
fn actor_disposes_owned_session_when_work_panics() {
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
            Duration::from_secs(60),
        );
        router
            .handle()
            .update(key, BotUpdate::Panic)
            .await
            .expect("route panicking update");

        assert!(
            signaled(&dispose_rx, Duration::from_secs(1)).await,
            "panic path did not dispose the owned session"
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
        let stored = state.store.get("10::20").await.expect("topic state");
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
