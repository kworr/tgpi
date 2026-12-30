use stacked_errors::StackableErr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use log::warn;
use serde::Deserialize;
use serde_json::Value;
use smol::channel as mpsc;

use crate::config::TgpiConfig;
use crate::error::{Result, pi_process, pi_session};
use crate::pi::rpc::{
    PromptDisposition, QueueMode, RpcClient, RpcClientOptions, RpcImage, collect_until_settled,
};
use crate::pi::session::{
    PiEvent, PiSession, PromptGate, PromptResponse, SessionContext, SessionInfo, SessionStats,
};

mod mapper;
use mapper::EventMapper;

const ABORT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);
const TERMINAL_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
/// A summary of a large context takes longer than one turn's request.
const COMPACTION_TIMEOUT: Duration = Duration::from_secs(600);

/// Persistent RPC-backed Pi session used by the production registry.
pub struct RpcSession {
    client: RpcClient,
    ctx: SessionContext,
    info: Arc<Mutex<SessionInfo>>,
    timeout: Duration,
    /// Compact after a turn above this many context tokens; 0 disables it.
    compact_threshold_tokens: u64,
}

impl std::fmt::Debug for RpcSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RpcSession")
            .field("ctx", &self.ctx)
            .field("info", &self.info())
            .finish()
    }
}

fn new_client_options(
    workspace: &std::path::Path,
    program: PathBuf,
    session_path: PathBuf,
) -> RpcClientOptions {
    RpcClientOptions {
        program,
        cwd: Some(workspace.to_path_buf()),
        session_path: Some(session_path),
        ..RpcClientOptions::default()
    }
}

impl RpcSession {
    pub async fn create(
        config: Arc<TgpiConfig>,
        ctx: SessionContext,
        bootstrap_session_path: Option<PathBuf>,
    ) -> Result<Self> {
        let session_path = match bootstrap_session_path {
            Some(path) if path.exists() => path,
            _ => {
                let session_id = uuid::Uuid::new_v4().to_string();
                let directory = dirs::data_dir()
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join("tgpi")
                    .join("sessions")
                    .join(session_id);
                smol::fs::create_dir_all(&directory).await.stack()?;
                directory.join("session.jsonl")
            }
        };
        // Pi global settings own the default model for every new process.
        let program = which::which("pi")
            .map_err(|_| pi_process("`pi` CLI not found on PATH"))
            .stack()?;
        let options = new_client_options(&config.workspace, program, session_path);
        Self::with_client(
            options,
            ctx,
            config.workspace.clone(),
            Duration::from_secs(config.pi_timeout_secs),
            config.pi_compact_threshold_tokens,
        )
        .await
    }

    pub(crate) async fn with_client(
        options: RpcClientOptions,
        ctx: SessionContext,
        workspace: PathBuf,
        timeout: Duration,
        compact_threshold_tokens: u64,
    ) -> Result<Self> {
        let requested_path = options.session_path.clone();
        let client = RpcClient::start(options).await?;
        let initialized = async {
            client.set_steering_mode(QueueMode::OneAtATime).await?;
            client.get_state().await
        }
        .await;
        let state = match initialized {
            Ok(state) => state,
            Err(error) => {
                client.stop().await;
                return Err(error);
            }
        };
        let Some(session_path) = state
            .session_file
            .clone()
            .map(PathBuf::from)
            .or(requested_path)
        else {
            client.stop().await;
            return Err(pi_session(
                "RPC get_state returned no session file".to_string(),
            ));
        };
        let model = state.model.as_ref().map(|model| {
            format!("{}/{}", model.provider, model.id)
        });
        let info = SessionInfo {
            session_id: state.session_id.clone(),
            session_path,
            workspace,
            model,
            session_name: state.session_name.clone(),
        };
        Ok(Self {
            client,
            ctx,
            info: Arc::new(Mutex::new(info)),
            timeout,
            compact_threshold_tokens,
        })
    }

    /// Whether a finished turn leaves enough context to compact. `None` means pi reports no
    /// fresh usage yet, which is the case right after a compaction, so nothing happens.
    fn above_compact_threshold(&self, tokens: Option<u64>) -> bool {
        above_compact_threshold(tokens, self.compact_threshold_tokens)
    }

    async fn resolve_model(&self, value: &str) -> Result<(String, String)> {
        if value.contains('/') {
            return parse_model(value);
        }
        let models = self.client.get_available_models().await?;
        let mut matches = models.into_iter().filter(|model| model.id == value);
        let Some(model) = matches.next() else {
            return Err(pi_session(format!("Model not found: {value}")));
        };
        if matches.next().is_some() {
            return Err(pi_session(format!(
                "Model ID is ambiguous; use provider/model: {value}"
            )));
        }
        Ok((model.provider, model.id))
    }

    async fn fail_turn<T>(&self, error: stacked_errors::Error) -> Result<T> {
        if let Err(abort_error) = self.client.abort().await {
            warn!("failed to abort erroneous RPC turn: {abort_error}");
        }
        Err(error)
    }

    async fn run(
        &self,
        text: &str,
        images: Vec<RpcImage>,
        tx: &mpsc::Sender<PiEvent>,
        gate: Option<&PromptGate>,
    ) -> Result<PromptResponse> {
        let records = self.client.subscribe();
        let disposition = match gate {
            Some(gate) => {
                let Some(disposition) = self.client.prompt_gated(text, images, gate).await? else {
                    return Ok(PromptResponse::empty());
                };
                disposition
            }
            None => self.client.prompt(text, images).await?,
        };
        let mut mapper = EventMapper::default();
        let timeout = self.timeout;
        let events = async {
            if disposition == PromptDisposition::Handled {
                while let Ok(record) = records.try_recv() {
                    send_mapped(&mut mapper, record, tx).await?;
                }
                return mapper.finish_result();
            }

            loop {
                match records.recv().await {
                    Ok(record) => {
                        let settled = record.get("type").and_then(Value::as_str)
                            == Some("agent_settled");
                        if !settled {
                            send_mapped(&mut mapper, record, tx).await?;
                        }
                        if settled {
                            if let Some(event) = mapper.finish() {
                                send_event(tx, event).await?;
                            }
                            return mapper.finish_result();
                        }
                    }
                    Err(_) => {
                        return Err(pi_process(self.client.exit_error().unwrap_or_else(|| {
                            "RPC event stream closed before agent_settled".to_string()
                        })));
                    }
                }
            }
        };
        let result = smol::future::or(async { Some(events.await) }, async {
            smol::Timer::after(timeout).await;
            None
        })
        .await;
        match result {
            Some(Ok(response)) => Ok(response),
            Some(Err(error)) => {
                let failure = self.fail_turn(error).await;
                if let Err(flush_error) = flush_tool_outputs(&mut mapper, tx).await {
                    warn!("failed to flush terminal tool output: {flush_error}");
                }
                failure
            }
            None => {
                let error = pi_process(format!(
                    "pi RPC turn timed out after {}s",
                    timeout.as_secs_f64()
                ));
                let failure = self.fail_turn(error).await;
                if let Err(flush_error) = flush_tool_outputs(&mut mapper, tx).await {
                    warn!("failed to flush terminal tool output: {flush_error}");
                }
                failure
            }
        }
    }

    async fn prompt_internal(
        &self,
        text: &str,
        images: Vec<RpcImage>,
        gate: Option<&PromptGate>,
    ) -> Result<PromptResponse> {
        let (tx, rx) = mpsc::unbounded();
        let drain = smol::spawn(async move {
            while rx.recv().await.is_ok() {}
        });
        let result = self.run(text, images, &tx, gate).await;
        drop(tx);
        drain.await;
        result
    }
}

async fn send_event(tx: &mpsc::Sender<PiEvent>, event: PiEvent) -> Result<()> {
    tx.send(event)
        .await
        .map_err(|_| pi_session("pi event receiver stopped"))
}

async fn send_mapped(
    mapper: &mut EventMapper,
    record: Value,
    tx: &mpsc::Sender<PiEvent>,
) -> Result<()> {
    for event in mapper.map(record)? {
        send_event(tx, event).await?;
    }
    Ok(())
}

async fn flush_tool_outputs(
    mapper: &mut EventMapper,
    tx: &mpsc::Sender<PiEvent>,
) -> Result<()> {
    let events = mapper.drain_tool_outputs();
    let flush: Result<()> = smol::future::or(
        async {
            for event in events {
                send_event(tx, event).await?;
            }
            Ok(())
        },
        async {
            smol::Timer::after(TERMINAL_FLUSH_TIMEOUT).await;
            Err(pi_session("terminal tool output flush timed out"))
        },
    )
    .await;
    flush
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// A configured threshold is met only by fresh usage above it.
fn above_compact_threshold(tokens: Option<u64>, threshold: u64) -> bool {
    threshold > 0 && tokens.is_some_and(|tokens| tokens > threshold)
}

fn parse_model(value: &str) -> Result<(String, String)> {
    let (provider, model) = value
        .split_once('/')
        .ok_or_else(|| pi_session(format!("RPC model must be provider/model: {value}")))
        .stack()?;
    if provider.is_empty() || model.is_empty() {
        return Err(pi_session(format!(
            "RPC model must be provider/model: {value}"
        )));
    }
    Ok((provider.to_string(), model.to_string()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcStats {
    session_id: String,
    total_messages: usize,
    tokens: RpcTokens,
    cost: f64,
}

#[derive(Deserialize)]
struct RpcTokens {
    input: u64,
    output: u64,
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

async fn load_images(paths: &[PathBuf]) -> Result<Vec<RpcImage>> {
    let mut images = Vec::new();
    for path in paths {
        let bytes = smol::fs::read(path)
            .await
            .stack_err(crate::error::PiSessionError(format!(
                "cannot read image {}",
                path.display()
            )))?;
        let mime = image_mime(&bytes)
            .ok_or_else(|| pi_session(format!("unsupported image format: {}", path.display())))
            .stack()?;
        images.push(RpcImage::from_bytes(&bytes, mime)?);
    }
    Ok(images)
}

#[async_trait::async_trait]
impl PiSession for RpcSession {
    fn info(&self) -> SessionInfo {
        lock(&self.info).clone()
    }

    async fn selected_model(&self) -> Option<String> {
        self.info().model
    }

    async fn stats(&self) -> SessionStats {
        let result = async {
            let value = self.client.get_session_stats().await?;
            let stats: RpcStats = serde_json::from_value(value).stack_err(
                crate::error::PiProcessError("Invalid RPC session stats".to_string()),
            )?;
            Ok::<SessionStats, stacked_errors::Error>(SessionStats {
                session_id: stats.session_id,
                total_messages: stats.total_messages,
                tokens_in: stats.tokens.input,
                tokens_out: stats.tokens.output,
                cost: stats.cost,
            })
        }
        .await;
        match result {
            Ok(stats) => stats,
            Err(error) => {
                warn!("cannot read RPC session stats: {error}");
                SessionStats {
                    session_id: self.info().session_id,
                    total_messages: 0,
                    tokens_in: 0,
                    tokens_out: 0,
                    cost: 0.0,
                }
            }
        }
    }

    /// Compact once the finished turn left the context above the threshold. The turn already
    /// answered the user, so a failure is logged instead of failing the turn, and a session that
    /// started another turn meanwhile is left alone because `compact` aborts a run.
    async fn compact_if_large(&self) -> Result<()> {
        if !self.above_compact_threshold(self.client.get_context_tokens().await?) {
            return Ok(());
        }
        if self.client.get_state().await?.is_streaming {
            warn!("automatic compaction skipped: a turn is running");
            return Ok(());
        }
        let tokens_before = self.client.compact(COMPACTION_TIMEOUT).await?;
        log::info!("automatic compaction summarized {tokens_before} context tokens");
        Ok(())
    }

    async fn prompt(&self, text: &str) -> Result<PromptResponse> {
        self.prompt_internal(text, Vec::new(), None).await
    }

    async fn prompt_gated(
        &self,
        text: &str,
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        self.prompt_internal(text, Vec::new(), Some(gate)).await
    }

    async fn prompt_with_images(
        &self,
        text: &str,
        images: &[PathBuf],
    ) -> Result<PromptResponse> {
        let images = load_images(images).await?;
        self.prompt_internal(text, images, None).await
    }

    async fn prompt_with_images_gated(
        &self,
        text: &str,
        images: &[PathBuf],
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        let images = load_images(images).await?;
        self.prompt_internal(text, images, Some(gate)).await
    }

    async fn prompt_streaming(
        &self,
        text: &str,
        tx: mpsc::Sender<PiEvent>,
    ) -> Result<PromptResponse> {
        self.run(text, Vec::new(), &tx, None).await
    }

    async fn prompt_streaming_gated(
        &self,
        text: &str,
        tx: mpsc::Sender<PiEvent>,
        gate: &PromptGate,
    ) -> Result<PromptResponse> {
        self.run(text, Vec::new(), &tx, Some(gate)).await
    }

    async fn steer(&self, text: &str, images: &[PathBuf]) -> Result<()> {
        let images = load_images(images).await?;
        self.client.steer(text, images).await?;
        Ok(())
    }

    async fn is_running(&self) -> Result<bool> {
        self.client
            .get_state()
            .await
            .map(|state| state.is_streaming)
    }

    async fn abort(&self) -> Result<()> {
        let mut records = self.client.subscribe();
        self.client.abort().await?;
        let state = self.client.get_state().await;
        if matches!(&state, Ok(state) if !state.is_streaming) {
            return Ok(());
        }
        if let Err(error) = state {
            warn!("cannot confirm RPC state after abort; waiting for agent_settled: {error}");
        }
        collect_until_settled(&mut records, ABORT_CONFIRM_TIMEOUT)
            .await
            .map(drop)
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        let (provider, model_id) = self.resolve_model(model).await?;
        let selected = self.client.set_model(&provider, &model_id).await?;
        lock(&self.info).model = Some(format!("{}/{}", selected.provider, selected.id));
        Ok(())
    }

    async fn dispose(&self) -> Result<()> {
        self.client.stop().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;

    #[test]
    fn rpc_events_keep_turns_and_tool_messages_separate() {
        let mut mapper = EventMapper::default();
        assert!(matches!(
            mapper.map(json!({"type": "turn_start"})).expect("turn start")[..],
            [PiEvent::TurnStart]
        ));
        let delta = mapper
            .map(json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "text_delta", "delta": "first "}
            }))
            .expect("delta");
        assert!(matches!(&delta[..], [PiEvent::TextDelta { delta }] if delta == "first "));
        let tool = mapper
            .map(json!({
                "type": "tool_execution_start",
                "toolCallId": "call-1",
                "toolName": "bash",
                "args": {"command": "cargo test"}
            }))
            .expect("tool start");
        assert!(matches!(&tool[..], [PiEvent::ToolStart { tool_call_id, .. }] if tool_call_id == "call-1"));
        let done = mapper
            .map(json!({
                "type": "tool_execution_end",
                "toolCallId": "call-1",
                "result": {"content": [{"type": "text", "text": "ok"}]},
                "isError": false,
                "durationMs": 12
            }))
            .expect("tool end");
        assert_eq!(done.len(), 2);
        let message = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "first answer"}],
            "usage": {"input": 10, "output": 5, "cost": {"total": 0.25}}
        });
        let ended = mapper
            .map(json!({"type": "turn_end", "message": message}))
            .expect("turn end");
        assert!(matches!(&ended[..], [PiEvent::Usage { .. }, PiEvent::TurnEnd { text }] if text == "first answer"));

        mapper.map(json!({"type": "turn_start"})).expect("second start");
        mapper
            .map(json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": "text_delta", "delta": "second answer"}
            }))
            .expect("second delta");
        let ended = mapper
            .map(json!({"type": "turn_end", "message": null}))
            .expect("second end");
        assert!(matches!(&ended[..], [PiEvent::TurnEnd { text }] if text == "second answer"));
        assert_eq!(mapper.into_result().expect("response").text, "second answer");
    }

    #[test]
    fn cumulative_tool_updates_emit_only_new_output() {
        let mut mapper = EventMapper::default();
        let update = |mapper: &mut EventMapper, id: &str, text: &str| {
            mapper
                .map(json!({
                    "type": "tool_execution_update",
                    "toolCallId": id,
                    "partialResult": {"content": [{"type": "text", "text": text}]}
                }))
                .expect("tool update")
        };

        let first = update(&mut mapper, "call-1", "one");
        assert!(first.is_empty(), "{first:?}");
        let second = update(&mut mapper, "call-1", "one\ntwo");
        assert!(matches!(&second[..], [PiEvent::ToolOutput { output, .. }] if output == "one\n"));
        let repeated = update(&mut mapper, "call-1", "one\ntwo");
        assert!(repeated.is_empty());

        let end = mapper
            .map(json!({
                "type": "tool_execution_end",
                "toolCallId": "call-1",
                "result": {"content": [{"type": "text", "text": "one\ntwo"}]},
                "isError": false,
                "durationMs": 5
            }))
            .expect("tool end");
        assert!(matches!(
            &end[..],
            [PiEvent::ToolOutput { output, .. }, PiEvent::ToolEnd { tool_call_id, .. }]
                if output == "two" && tool_call_id == "call-1"
        ));

        let delta_one = update(&mut mapper, "call-2", "one");
        assert!(delta_one.is_empty(), "{delta_one:?}");
        let delta_two = update(&mut mapper, "call-2", "two");
        assert!(delta_two.is_empty(), "{delta_two:?}");
        let delta_end = mapper
            .map(json!({
                "type": "tool_execution_end",
                "toolCallId": "call-2",
                "result": {"content": [{"type": "text", "text": "onetwo"}]}
            }))
            .expect("delta end");
        assert!(matches!(
            &delta_end[..],
            [PiEvent::ToolOutput { output, .. }, PiEvent::ToolEnd { tool_call_id, .. }]
                if output == "onetwo" && tool_call_id == "call-2"
        ));
    }

    #[test]
    fn user_messages_after_the_initial_prompt_mark_steering() {
        let mut mapper = EventMapper::default();
        let initial = mapper
            .map(json!({
                "type": "message_start",
                "message": {"role": "user", "content": "initial prompt"}
            }))
            .expect("initial user message");
        assert!(initial.is_empty());

        let assistant = mapper
            .map(json!({
                "type": "message_start",
                "message": {"role": "assistant", "content": []}
            }))
            .expect("assistant message start");
        assert!(assistant.is_empty());

        let steered = mapper
            .map(json!({
                "type": "message_start",
                "message": {"role": "user", "content": "change direction"}
            }))
            .expect("steered user message");
        assert!(matches!(&steered[..], [PiEvent::Steer]));
    }

    #[test]
    fn mapper_drain_tool_outputs_emits_pending_fragments() {
        let mut mapper = EventMapper::default();
        let update = mapper
            .map(json!({
                "type": "tool_execution_update",
                "toolCallId": "call-1",
                "partialResult": {"content": [{"type": "text", "text": "fatal diagnostic"}]}
            }))
            .expect("tool update");
        assert!(update.is_empty());
        let drained = mapper.drain_tool_outputs();
        assert!(matches!(
            &drained[..],
            [PiEvent::ToolOutput { tool_call_id, output, is_error: false }]
                if tool_call_id == "call-1" && output == "fatal diagnostic"
        ));
        assert!(mapper.drain_tool_outputs().is_empty());
    }

    #[test]
    fn command_output_is_an_answer_and_provider_errors_are_returned() {
        let mut mapper = EventMapper::default();
        let output = mapper
            .map(json!({"type": "command_output", "text": "context report"}))
            .expect("command output");
        assert!(matches!(&output[..], [PiEvent::TurnEnd { text }] if text == "context report"));
        assert_eq!(mapper.into_result().expect("response").text, "context report");

        let mut mapper = EventMapper::default();
        mapper
            .map(json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "partial"}],
                    "stopReason": "error",
                    "errorMessage": "provider failed"
                }
            }))
            .expect("error message");
        assert!(
            mapper
                .into_result()
                .expect_err("provider error")
                .to_string()
                .contains("pi session error: provider failed")
        );
    }

    #[test]
    fn session_streams_prompts_images_stats_and_model_changes() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let program = adapter_script(dir.path(), "adapter-rpc.sh", ADAPTER_RPC);
        smol::block_on(async {
            let options = RpcClientOptions {
                program,
                cwd: Some(dir.path().to_path_buf()),
                session_path: Some(dir.path().join("session.jsonl")),
                request_timeout: Duration::from_secs(1),
                ..RpcClientOptions::default()
            };
            let ctx = SessionContext {
                chat_id: 1,
                message_thread_id: 20,
            };
            let session = RpcSession::with_client(
                options,
                ctx,
                dir.path().to_path_buf(),
                Duration::from_secs(1),
                0,
            )
            .await
            .expect("RPC session");
            assert_eq!(session.info().session_id, "session-1");
            assert_eq!(
                session.info().session_path,
                PathBuf::from("/tmp/session.jsonl")
            );
            assert_eq!(session.info().model.as_deref(), Some("p/m"));
            assert_eq!(session.info().session_name.as_deref(), Some("named"));

            let image_path = dir.path().join("pixel.png");
            std::fs::write(&image_path, b"\x89PNG\r\n\x1a\nimage").expect("image");
            let response = session
                .prompt_with_images("image", &[image_path])
                .await
                .expect("image prompt");
            assert_eq!(response.text, "answer");

            let (tx, rx) = mpsc::unbounded();
            let response = session
                .prompt_streaming("hello", tx)
                .await
                .expect("streaming prompt");
            assert_eq!(response.text, "answer");
            let mut events = Vec::new();
            while let Ok(event) = rx.recv().await {
                events.push(event);
            }
            assert!(matches!(events.first(), Some(PiEvent::TurnStart)));
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, PiEvent::Usage { .. }))
                    .count(),
                1
            );
            assert!(matches!(
                events.last(),
                Some(PiEvent::TurnEnd { text }) if text == "answer"
            ));

            let stats = session.stats().await;
            assert_eq!(stats.total_messages, 2);
            assert_eq!((stats.tokens_in, stats.tokens_out), (10, 5));
            assert_eq!(stats.cost, 0.25);
            session.set_model("p/m2").await.expect("set model");
            assert_eq!(session.selected_model().await.as_deref(), Some("p/m2"));
            session.set_model("m2").await.expect("catalog model");
            assert_eq!(session.selected_model().await.as_deref(), Some("p/m2"));
            session.abort().await.expect("abort");
            session.dispose().await.expect("dispose");

            let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
                .expect("command log");
            let prompts: Vec<_> = log
                .lines()
                .filter(|line| line.contains("\"type\":\"prompt\""))
                .collect();
            assert_eq!(prompts.len(), 2);
            assert!(prompts.iter().any(|line| line.contains("\"images\"")));
            assert!(log.contains("\"modelId\":\"m2\""));
        assert!(log.contains("\"type\":\"get_available_models\""));
            assert!(
                log.find("\"type\":\"clear_queue\"")
                    .zip(log.find("\"type\":\"abort\""))
                    .is_some_and(|(clear, abort)| clear < abort)
            );
        });
    }

    #[test]
    fn session_steers_while_prompt_is_running() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let program = adapter_script(dir.path(), "adapter-steering.sh", ADAPTER_RPC);
        smol::block_on(async {
            let options = RpcClientOptions {
                program,
                cwd: Some(dir.path().to_path_buf()),
                request_timeout: Duration::from_secs(1),
                ..RpcClientOptions::default()
            };
            let session = Arc::new(
                RpcSession::with_client(
                    options,
                    SessionContext {
                        chat_id: 1,
                        message_thread_id: 20,
                    },
                    dir.path().to_path_buf(),
                    Duration::from_secs(1),
                    0,
                )
                .await
                .expect("RPC session"),
            );
            let (tx, rx) = mpsc::unbounded();
            let running = {
                let session = session.clone();
                smol::spawn(async move { session.prompt_streaming("wait", tx).await })
            };
            let first = smol::future::or(
                async { Some(rx.recv().await) },
                async {
                    smol::Timer::after(Duration::from_secs(1)).await;
                    None
                },
            )
            .await
            .expect("turn start timeout")
            .expect("turn start event");
            assert!(matches!(first, PiEvent::TurnStart));

            session.steer("next", &[]).await.expect("steer prompt");
            let response = running.await.expect("steered prompt response");
            assert_eq!(response.text, "steered");
            let mut events = Vec::new();
            while let Ok(event) = rx.recv().await {
                events.push(event);
            }
            assert!(events.iter().any(|event| matches!(
                event,
                PiEvent::TextDelta { delta } if delta == "steered"
            )));
            session.dispose().await.expect("dispose");

            let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
                .expect("command log");
            assert!(
                log.find("\"type\":\"prompt\"")
                    .zip(log.find("\"type\":\"steer\""))
                    .is_some_and(|(prompt, steer)| prompt < steer),
                "{log}"
            );
        });
    }

    #[test]
    fn session_turn_deadline_aborts() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let body = ADAPTER_RPC.replace(
            "            printf '{\"type\":\"agent_settled\",\"aborted\":false}\\n' ;;",
            "            ;;",
        );
        assert_ne!(body, ADAPTER_RPC);
        let program = adapter_script(dir.path(), "adapter-no-settled.sh", &body);
        smol::block_on(async {
            let options = RpcClientOptions {
                program,
                cwd: Some(dir.path().to_path_buf()),
                request_timeout: Duration::from_secs(1),
                ..RpcClientOptions::default()
            };
            let session = RpcSession::with_client(
                options,
                SessionContext {
                    chat_id: 1,
                    message_thread_id: 20,
                },
                dir.path().to_path_buf(),
                Duration::from_millis(20),
                0,
            )
            .await
            .expect("RPC session");
            let (tx, _rx) = mpsc::unbounded();
            let error = session
                .prompt_streaming("hello", tx)
                .await
                .expect_err("turn deadline");
            assert!(error.to_string().contains("timed out"), "{error}");
            session.dispose().await.expect("dispose");
            let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
                .expect("command log");
            assert!(log.contains("\"type\":\"abort\""));
        });
    }

    #[test]
    fn turn_deadline_covers_event_forwarding() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let body = ADAPTER_RPC.replace(
            concat!(
                "            printf '{\"type\":\"turn_start\"}\\n'\n",
                "            case \"$line\" in"
            ),
            concat!(
                "            printf '{\"type\":\"turn_start\"}\\n'\n",
                "            printf '{\"type\":\"tool_execution_update\",\"toolCallId\":\"call-1\",\"partialResult\":{\"content\":[{\"type\":\"text\",\"text\":\"tail\"}]}}\\n'\n",
                "            case \"$line\" in"
            ),
        );
        assert_ne!(body, ADAPTER_RPC);
        let program = adapter_script(dir.path(), "adapter-slow-receiver.sh", &body);
        smol::block_on(async {
            let session = RpcSession::with_client(
                RpcClientOptions {
                    program,
                    cwd: Some(dir.path().to_path_buf()),
                    request_timeout: Duration::from_secs(1),
                    ..RpcClientOptions::default()
                },
                SessionContext {
                    chat_id: 1,
                    message_thread_id: 20,
                },
                dir.path().to_path_buf(),
                Duration::from_millis(50),
                0,
            )
            .await
            .expect("RPC session");

            let (tx, rx) = mpsc::bounded(1);
            let result = smol::future::or(
                async { Some(session.prompt_streaming("hello", tx).await) },
                async {
                    smol::Timer::after(Duration::from_secs(3)).await;
                    None
                },
            )
            .await;
            let error = result
                .expect("terminal flush blocked the turn deadline")
                .expect_err("blocked forwarding must hit the turn deadline");
            assert!(error.to_string().contains("timed out"), "{error}");
            let event = rx.try_recv().expect("turn_start was not queued");
            assert!(
                matches!(event, PiEvent::TurnStart),
                "unexpected event: {event:?}"
            );
            assert!(
                rx.try_recv().is_err(),
                "terminal flush delivered into a full channel"
            );
            let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
                .expect("command log");
            assert!(log.contains("\"type\":\"abort\""));
            session.dispose().await.expect("dispose");
        });
    }

    #[test]
    fn process_exit_fails_turn_with_exit_message() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let body = r#"
while IFS= read -r line; do
    printf '%s\n' "$line" >> rpc-commands.jsonl
    rest=${line#*\"id\":\"}
    id=${rest%%\"*}
    case "$line" in
        *'"type":"set_steering_mode"'*)
            printf '{"id":"%s","type":"response","command":"set_steering_mode","success":true}\n' "$id" ;;
        *'"type":"get_state"'*)
            printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"session-1","sessionFile":"/tmp/session.jsonl","sessionName":"named","isStreaming":false,"model":{"id":"m","provider":"p"}}}\n' "$id" ;;
        *'"type":"prompt"'*)
            printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started","agentInvoked":true}}\n' "$id"
            exit 1 ;;
        *)
            printf '{"id":"%s","type":"response","success":false,"error":"unexpected command"}\n' "$id" ;;
    esac
done
"#;
        let program = adapter_script(dir.path(), "adapter-exit.sh", body);
        smol::block_on(async {
            let session = RpcSession::with_client(
                RpcClientOptions {
                    program,
                    cwd: Some(dir.path().to_path_buf()),
                    request_timeout: Duration::from_secs(1),
                    ..RpcClientOptions::default()
                },
                SessionContext {
                    chat_id: 1,
                    message_thread_id: 20,
                },
                dir.path().to_path_buf(),
                Duration::from_secs(5),
                0,
            )
            .await
            .expect("RPC session");

            let (tx, _rx) = mpsc::unbounded();
            let started = Instant::now();
            let error = session
                .prompt_streaming("hello", tx)
                .await
                .expect_err("process exit must fail the turn");
            assert!(
                error.to_string().contains("Agent process exited"),
                "{error}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "turn waited for its timeout"
            );
            session.dispose().await.expect("dispose");
        });
    }

    #[test]
    fn abort_attempts_cancellation_when_state_query_fails() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let body = ADAPTER_RPC
            .replace(
                r#"        *'"type":"get_state"'*)
            printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"session-1","sessionFile":"/tmp/session.jsonl","sessionName":"named","isStreaming":false,"model":{"id":"m","provider":"p"}}}\n' "$id" ;;"#,
                r#"        *'"type":"get_state"'*)
            if [ -f abort-sent ]; then
                printf '{"id":"%s","type":"response","command":"get_state","success":false,"error":"state unavailable"}\n' "$id"
            else
                printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"session-1","sessionFile":"/tmp/session.jsonl","sessionName":"named","isStreaming":false,"model":{"id":"m","provider":"p"}}}\n' "$id"
            fi ;;"#,
            )
            .replace(
                r#"        *'"type":"abort"'*)
            printf '{"id":"%s","type":"response","command":"abort","success":true}\n' "$id" ;;"#,
                r#"        *'"type":"abort"'*)
            printf '{"id":"%s","type":"response","command":"abort","success":true}\n' "$id"
            : > abort-sent
            printf '{"type":"agent_settled","aborted":true}\n' ;;"#,
            );
        assert!(body.contains("abort-sent"));
        let program = adapter_script(dir.path(), "adapter-abort-state-error.sh", &body);
        smol::block_on(async {
            let session = RpcSession::with_client(
                RpcClientOptions {
                    program,
                    cwd: Some(dir.path().to_path_buf()),
                    request_timeout: Duration::from_secs(1),
                    ..RpcClientOptions::default()
                },
                SessionContext {
                    chat_id: 1,
                    message_thread_id: 20,
                },
                dir.path().to_path_buf(),
                Duration::from_secs(1),
                0,
            )
            .await
            .expect("RPC session");

            session
                .abort()
                .await
                .expect("abort despite the state query failure");
            assert!(dir.path().join("abort-sent").exists());
            let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
                .expect("command log");
            assert!(log.contains("\"type\":\"abort\""));
            session.dispose().await.expect("dispose");
        });
    }

    #[test]
    fn abort_waits_until_rpc_turn_settles() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let body = ADAPTER_RPC
            .replace("\"isStreaming\":false", "\"isStreaming\":true")
            .replace(
                r#"            printf '{"id":"%s","type":"response","command":"abort","success":true}\n' "$id" ;;"#,
                r#"            printf '{"id":"%s","type":"response","command":"abort","success":true}\n' "$id"
            sleep 1
            printf done > abort-settled
            printf '{"type":"agent_settled","aborted":true}\n' ;;"#,
            );
        assert!(body.contains("abort-settled"));
        let program = adapter_script(dir.path(), "adapter-delayed-abort.sh", &body);
        smol::block_on(async {
            let session = RpcSession::with_client(
                RpcClientOptions {
                    program,
                    cwd: Some(dir.path().to_path_buf()),
                    request_timeout: Duration::from_secs(2),
                    ..RpcClientOptions::default()
                },
                SessionContext {
                    chat_id: 1,
                    message_thread_id: 20,
                },
                dir.path().to_path_buf(),
                Duration::from_secs(1),
                0,
            )
            .await
            .expect("RPC session");

            session.abort().await.expect("confirmed abort");
            assert!(
                dir.path().join("abort-settled").exists(),
                "abort returned before agent_settled"
            );
            session.dispose().await.expect("dispose");
        });
    }

    #[test]
    fn rpc_run_state_comes_from_get_state() {
        for (streaming, expected) in [("false", false), ("true", true)] {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let body = ADAPTER_RPC.replace(
                "\"isStreaming\":false",
                &format!("\"isStreaming\":{streaming}"),
            );
            assert!(body.contains(&format!("\"isStreaming\":{streaming}")));
            let program = adapter_script(dir.path(), "adapter-state.sh", &body);
            smol::block_on(async {
                let session = RpcSession::with_client(
                    RpcClientOptions {
                        program,
                        cwd: Some(dir.path().to_path_buf()),
                        request_timeout: Duration::from_secs(1),
                        ..RpcClientOptions::default()
                    },
                    SessionContext {
                        chat_id: 1,
                        message_thread_id: 20,
                    },
                    dir.path().to_path_buf(),
                    Duration::from_secs(1),
                    0,
                )
                .await
                .expect("RPC session");
                assert_eq!(session.is_running().await.expect("run state"), expected);
                session.dispose().await.expect("dispose");
            });
        }
    }

    #[test]
    fn new_client_options_leave_default_model_to_pi_global_settings() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session_path = dir.path().join("session.jsonl");
        let options = new_client_options(
            dir.path(),
            PathBuf::from("pi"),
            session_path.clone(),
        );

        assert_eq!(options.cwd, Some(dir.path().to_path_buf()));
        assert_eq!(options.session_path, Some(session_path));
        assert_eq!(options.provider, None);
        assert_eq!(options.model, None);
    }

    #[test]
    fn compaction_needs_fresh_usage_above_the_threshold() {
        assert!(above_compact_threshold(Some(400_001), 400_000));
        assert!(!above_compact_threshold(Some(400_000), 400_000));
        assert!(!above_compact_threshold(None, 400_000));
        assert!(!above_compact_threshold(Some(900_000), 0));
    }

    #[test]
    fn session_compacts_once_a_turn_left_a_large_context() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let program = adapter_script(dir.path(), "adapter-compact.sh", ADAPTER_AUTOCOMPACT);
        smol::block_on(async {
            let session = RpcSession::with_client(
                RpcClientOptions {
                    program,
                    cwd: Some(dir.path().to_path_buf()),
                    request_timeout: Duration::from_secs(1),
                    ..RpcClientOptions::default()
                },
                SessionContext {
                    chat_id: 1,
                    message_thread_id: 20,
                },
                dir.path().to_path_buf(),
                Duration::from_secs(1),
                1_000,
            )
            .await
            .expect("RPC session");
            session.compact_if_large().await.expect("first compaction");
            // The fake reports a small context after the summary: no second compaction.
            session.compact_if_large().await.expect("second check");
            session.dispose().await.expect("dispose");

            let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
                .expect("command log");
            assert_eq!(
                log.lines()
                    .filter(|line| line.contains("\"type\":\"compact\""))
                    .count(),
                1,
                "{log}"
            );
        });
    }

    #[test]
    fn model_ids_require_provider_and_model() {
        assert!(parse_model("model-only").is_err());
        assert!(parse_model("/model").is_err());
        assert_eq!(
            parse_model("provider/model/with/slashes").expect("model"),
            ("provider".to_string(), "model/with/slashes".to_string())
        );
    }

    const ADAPTER_RPC: &str = r#"
while IFS= read -r line; do
    printf '%s\n' "$line" >> rpc-commands.jsonl
    rest=${line#*\"id\":\"}
    id=${rest%%\"*}
    case "$line" in
        *'"type":"set_steering_mode"'*)
            printf '{"id":"%s","type":"response","command":"set_steering_mode","success":true}\n' "$id" ;;
        *'"type":"get_state"'*)
            printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"session-1","sessionFile":"/tmp/session.jsonl","sessionName":"named","isStreaming":false,"model":{"id":"m","provider":"p"}}}\n' "$id" ;;
        *'"type":"prompt"'*)
            printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started","agentInvoked":true}}\n' "$id"
            printf '{"type":"turn_start"}\n'
            case "$line" in
                *'"message":"wait"'*) ;;
                *)
                    printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"answer"}}\n'
                    printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"answer"}],"usage":{"input":10,"output":5,"cost":{"total":0.25}}}}\n'
                    printf '{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"answer"}],"usage":{"input":10,"output":5,"cost":{"total":0.25}}}}\n'
                    printf '{"type":"agent_settled","aborted":false}\n' ;;
            esac ;;
        *'"type":"steer"'*)
            printf '{"id":"%s","type":"response","command":"steer","success":true,"data":{"disposition":"queued"}}\n' "$id"
            printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"steered"}}\n'
            printf '{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"steered"}]}}\n'
            printf '{"type":"agent_settled","aborted":false}\n' ;;
        *'"type":"get_session_stats"'*)
            printf '{"id":"%s","type":"response","command":"get_session_stats","success":true,"data":{"sessionId":"session-1","totalMessages":2,"tokens":{"input":10,"output":5},"cost":0.25}}\n' "$id" ;;
        *'"type":"get_available_models"'*)
            printf '{"id":"%s","type":"response","command":"get_available_models","success":true,"data":{"models":[{"id":"m2","provider":"p"},{"id":"other","provider":"p"}]}}\n' "$id" ;;
        *'"type":"set_model"'*)
            printf '{"id":"%s","type":"response","command":"set_model","success":true,"data":{"id":"m2","provider":"p"}}\n' "$id" ;;
        *'"type":"clear_queue"'*)
            printf '{"id":"%s","type":"response","command":"clear_queue","success":true,"data":{"steering":[],"followUp":[]}}\n' "$id" ;;
        *'"type":"abort"'*)
            printf '{"id":"%s","type":"response","command":"abort","success":true}\n' "$id" ;;
        *)
            printf '{"id":"%s","type":"response","success":false,"error":"unexpected command"}\n' "$id" ;;
    esac
done
"#;

    const ADAPTER_AUTOCOMPACT: &str = r#"
context=5000
while IFS= read -r line; do
    printf '%s\n' "$line" >> rpc-commands.jsonl
    rest=${line#*\"id\":\"}
    id=${rest%%\"*}
    case "$line" in
        *'"type":"set_steering_mode"'*)
            printf '{"id":"%s","type":"response","command":"set_steering_mode","success":true}\n' "$id" ;;
        *'"type":"get_state"'*)
            printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"s","sessionFile":"/tmp/session.jsonl","isStreaming":false}}\n' "$id" ;;
        *'"type":"get_session_stats"'*)
            printf '{"id":"%s","type":"response","command":"get_session_stats","success":true,"data":{"sessionId":"s","totalMessages":1,"tokens":{"input":1,"output":1},"cost":0,"contextUsage":{"tokens":%s,"contextWindow":100000}}}\n' "$id" "$context"
            context=200 ;;
        *'"type":"compact"'*)
            printf '{"id":"%s","type":"response","command":"compact","success":true,"data":{"summary":"s","firstKeptEntryId":"e","tokensBefore":5000}}\n' "$id" ;;
        *)
            printf '{"id":"%s","type":"response","success":false,"error":"unexpected command"}\n' "$id" ;;
    esac
done
"#;

    fn adapter_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let write = "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$2\" && chmod 755 \"$2\"";
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", write, "sh", body, path.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
        path
    }
}
