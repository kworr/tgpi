use crate::error::pi_process;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize},
};
use std::time::Duration;

use crate::bot::router::Router;
use crate::pi::registry::{SessionFactory, SessionRegistry};
use crate::pi::session::{PromptResponse, SessionInfo, SessionStats};

use super::tests::{
    FakeSession, command, handler_state, loopback_client, read_json_request, signaled,
    text_message_with_id, write_json_response,
};
use super::*;

struct ControllableSession {
    inner: FakeSession,
    running: Arc<AtomicBool>,
    fail_state_query: bool,
    abort_calls: Arc<AtomicUsize>,
    abort_started: Option<mpsc::Sender<()>>,
    release_abort: Option<mpsc::Receiver<()>>,
    prompt_started: Option<mpsc::Sender<()>>,
    release_prompt: Option<mpsc::Receiver<()>>,
    prompt_finished: Option<mpsc::Sender<()>>,
    idle_after_submit: bool,
}

impl ControllableSession {
    async fn finish_streaming(
        &self,
        _tx: mpsc::Sender<crate::pi::session::PiEvent>,
    ) -> Result<PromptResponse> {
        // The idle run state must be visible before the prompt is reported as started: the
        // test asserts it as soon as it wakes on that signal.
        if self.idle_after_submit {
            self.running
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(started) = &self.prompt_started {
            started.send(()).await.ok();
        }
        if let Some(release) = &self.release_prompt {
            release.recv().await.ok();
        }
        self.running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(finished) = &self.prompt_finished {
            finished.send(()).await.ok();
        }
        Ok(FakeSession::empty_response())
    }
}

#[async_trait::async_trait]
impl PiSession for ControllableSession {
    fn info(&self) -> SessionInfo {
        self.inner.info()
    }

    async fn selected_model(&self) -> Option<String> {
        self.inner.selected_model().await
    }

    async fn stats(&self) -> SessionStats {
        self.inner.stats().await
    }

    async fn prompt(&self, text: &str) -> Result<PromptResponse> {
        self.inner.prompt(text).await
    }

    async fn prompt_with_images(
        &self,
        text: &str,
        images: &[std::path::PathBuf],
    ) -> Result<PromptResponse> {
        self.inner.prompt_with_images(text, images).await
    }

    async fn prompt_gated(
        &self,
        text: &str,
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        self.inner.prompt_gated(text, gate).await
    }

    async fn prompt_with_images_gated(
        &self,
        text: &str,
        images: &[std::path::PathBuf],
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        self.inner.prompt_with_images_gated(text, images, gate).await
    }

    async fn prompt_streaming_gated(
        &self,
        text: &str,
        tx: mpsc::Sender<crate::pi::session::PiEvent>,
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        let submitted = {
            let _guard = gate.lock();
            if !gate.try_submit() {
                false
            } else {
                self.inner.record(text);
                true
            }
        };
        if !submitted {
            return Ok(FakeSession::empty_response());
        }
        self.finish_streaming(tx).await
    }

    async fn prompt_streaming(
        &self,
        text: &str,
        tx: mpsc::Sender<crate::pi::session::PiEvent>,
    ) -> Result<PromptResponse> {
        self.inner.record(text);
        self.finish_streaming(tx).await
    }

    async fn steer(&self, text: &str, images: &[std::path::PathBuf]) -> Result<()> {
        self.inner.steer(text, images).await
    }

    async fn is_running(&self) -> Result<bool> {
        if self.fail_state_query {
            return Err(pi_process("state query failed"));
        }
        Ok(self.running.load(std::sync::atomic::Ordering::SeqCst))
    }

    async fn abort(&self) -> Result<()> {
        self.abort_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(started) = &self.abort_started {
            started.send(()).await.ok();
        }
        if let Some(release) = &self.release_abort {
            release.recv().await.ok();
        }
        self.running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        self.inner.set_model(model).await
    }

    async fn dispose(&self) -> Result<()> {
        self.inner.dispose().await
    }
}

async fn run_active_abort_case(fail_state_query: bool, idle_after_submit: bool) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: 20,
    };
    let (prompt_tx, prompt_rx) = mpsc::bounded(10);
    let (prompt_started_tx, prompt_started_rx) = mpsc::bounded(1);
    let (release_prompt_tx, release_prompt_rx) = mpsc::bounded(1);
    let (prompt_finished_tx, prompt_finished_rx) = mpsc::bounded(1);
    let (abort_started_tx, abort_started_rx) = mpsc::bounded(1);
    let (release_abort_tx, release_abort_rx) = mpsc::bounded(1);
    let abort_calls = Arc::new(AtomicUsize::new(0));
    let factory_abort_calls = abort_calls.clone();
    let running = Arc::new(AtomicBool::new(true));
    let factory_running = running.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let session_path = dir.path().join("session.jsonl");

    let factory: Arc<SessionFactory> = Arc::new(move |config, ctx, _bootstrap| {
        let calls = calls.clone();
        let prompts = prompt_tx.clone();
        let prompt_started = prompt_started_tx.clone();
        let release_prompt = release_prompt_rx.clone();
        let prompt_finished = prompt_finished_tx.clone();
        let abort_started = abort_started_tx.clone();
        let release_abort = release_abort_rx.clone();
        let abort_calls = factory_abort_calls.clone();
        let running = factory_running.clone();
        let session_path = session_path.clone();
        Box::pin(async move {
            let info = SessionInfo {
                session_id: ctx.to_string(),
                session_path,
                workspace: config.workspace.clone(),
                model: None,
                session_name: None,
            };
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                let session = ControllableSession {
                    inner: FakeSession::new(info, prompts),
                    running,
                    fail_state_query,
                    abort_calls,
                    abort_started: Some(abort_started),
                    release_abort: Some(release_abort),
                    prompt_started: Some(prompt_started),
                    release_prompt: Some(release_prompt),
                    prompt_finished: Some(prompt_finished),
                    idle_after_submit,
                };
                Ok(Arc::new(session) as Arc<dyn PiSession>)
            } else {
                Ok(Arc::new(FakeSession::new(info, prompts)) as Arc<dyn PiSession>)
            }
        })
    });
    let mut state = handler_state(dir.path());
    state.sessions = SessionRegistry::with_factory(state.config.clone(), state.store.clone(), factory);

    let listener = smol::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("loopback address");
    let bot = loopback_client(address);
    let (abort_seen_tx, abort_seen_rx) = mpsc::bounded(1);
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
            } else if request.get("reaction").is_some() || request.get("action").is_some() {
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
        .update(
            key.clone(),
            BotUpdate::Text(text_message_with_id(1, "active")),
        )
        .await
        .expect("route active prompt");
    assert!(
        signaled(&prompt_started_rx, Duration::from_secs(1)).await,
        "active prompt did not start"
    );
    let first_prompt = prompt_rx.recv().await.ok();
    if idle_after_submit {
        assert!(!running.load(std::sync::atomic::Ordering::SeqCst));
    }

    handle
        .update(key.clone(), command(Command::Abort))
        .await
        .expect("route abort");
    let abort_started = signaled(&abort_started_rx, Duration::from_secs(1)).await;
    release_abort_tx.send(()).await.ok();
    let acknowledged = signaled(&abort_seen_rx, Duration::from_secs(1)).await;
    release_prompt_tx.send(()).await.ok();
    let prompt_finished = signaled(&prompt_finished_rx, Duration::from_secs(1)).await;

    handle
        .update(
            key.clone(),
            BotUpdate::Text(text_message_with_id(3, "next")),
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
    smol::Timer::after(Duration::from_millis(50)).await;
    router.shutdown().await;
    server.cancel().await;

    assert!(
        abort_started,
        "active abort was not delegated to the session (state error: {fail_state_query})"
    );
    assert!(acknowledged, "abort was not acknowledged");
    assert!(
        prompt_finished,
        "dispatch was cancelled instead of finishing active prompt cleanup"
    );
    assert_eq!(first_prompt.as_deref(), Some("active"));
    assert_eq!(next_prompt.as_deref(), Some("next"));
    assert_eq!(abort_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn active_abort_preserves_dispatch_and_state_errors_do_not_cancel() {
    smol::block_on(async_compat::Compat::new(async {
        run_active_abort_case(false, false).await;
        run_active_abort_case(true, false).await;
        run_active_abort_case(false, true).await;
    }));
}
