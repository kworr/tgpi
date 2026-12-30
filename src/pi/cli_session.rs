use stacked_errors::StackableErr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use smol::io::{AsyncBufReadExt, BufReader};
use smol::process::Child;
use smol::channel as mpsc;
use smol::lock::Mutex;
use smol::stream::StreamExt;
use log::{error, info, warn};

use crate::config::TgpiConfig;
use crate::error::{Result, pi_process, pi_session};
use crate::pi::process as process_utils;
use crate::pi::session::*;

const CHILD_STOP_GRACE: Duration = Duration::from_secs(1);
const TERMINAL_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

async fn send_event(tx: &mpsc::Sender<PiEvent>, event: PiEvent) -> Result<()> {
    tx.send(event)
        .await
        .map_err(|_| pi_session("pi event receiver stopped"))
}

/// Pi session backed by the `pi` CLI subprocess.
///
/// Uses `pi --mode json --print` for structured streaming output.
/// Each line from stdout is a JSON event that gets parsed into `PiEvent`s.
#[allow(dead_code)]
pub struct CliSession {
    config: Arc<TgpiConfig>,
    ctx: SessionContext,
    session_path: PathBuf,
    workspace: PathBuf,
    session_id: String,
    model: Mutex<Option<String>>,
    /// Handle to the currently running child process (for abort).
    running_child: Arc<Mutex<Option<Child>>>,
}

impl std::fmt::Debug for CliSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliSession")
            .field("session_id", &self.session_id)
            .field("workspace", &self.workspace)
            .finish()
    }
}

// --- JSON event types from `pi --mode json` ---

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code)]
pub(crate) enum JsonEvent {
    #[serde(rename = "session")]
    Session { id: Option<String> },
    #[serde(rename = "agent_start")]
    AgentStart,
    #[serde(rename = "agent_end")]
    AgentEnd,
    #[serde(rename = "turn_start")]
    TurnStart,
    #[serde(rename = "turn_end")]
    TurnEnd { message: Option<JsonMessage> },
    #[serde(rename = "message_start")]
    MessageStart { message: JsonMessage },
    #[serde(rename = "message_end")]
    MessageEnd { message: JsonMessage },
    #[serde(rename = "message_update")]
    MessageUpdate { #[serde(rename = "assistantMessageEvent")] assistant_message_event: Option<AssistantMessageEvent> },
    #[serde(rename = "tool_execution_start")]
    ToolExecutionStart {
        #[serde(rename = "toolCallId")]
        tool_call_id: Option<String>,
        #[serde(rename = "toolName")]
        tool_name: Option<String>,
        args: Option<serde_json::Value>,
    },
    #[serde(rename = "tool_execution_update")]
    ToolExecutionUpdate {
        #[serde(rename = "toolCallId")]
        tool_call_id: Option<String>,
        #[serde(rename = "partialResult")]
        partial_result: Option<serde_json::Value>,
    },
    #[serde(rename = "tool_execution_end")]
    ToolExecutionEnd {
        #[serde(rename = "toolCallId")]
        tool_call_id: Option<String>,
        result: Option<serde_json::Value>,
        #[serde(rename = "isError")]
        is_error: Option<bool>,
        #[serde(rename = "durationMs")]
        duration_ms: Option<u64>,
    },
    /// Catch-all for unknown events.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub(crate) struct JsonMessage {
    pub(crate) role: Option<String>,
    content: Option<serde_json::Value>,
    pub(crate) usage: Option<JsonUsage>,
    #[serde(rename = "stopReason")]
    stop_reason: Option<String>,
    #[serde(rename = "errorMessage")]
    error_message: Option<String>,
    #[serde(rename = "responseId")]
    response_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) struct JsonUsage {
    pub(crate) input: Option<u64>,
    pub(crate) output: Option<u64>,
    #[serde(rename = "cacheRead")]
    cache_read: Option<u64>,
    #[serde(rename = "cacheWrite")]
    cache_write: Option<u64>,
    pub(crate) cost: Option<JsonCost>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub(crate) struct JsonCost {
    pub(crate) total: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) enum AssistantMessageEvent {
    #[serde(rename = "thinking_start")]
    ThinkingStart { content_index: Option<u32>, partial: Option<JsonMessage> },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { delta: String, content_index: Option<u32>, partial: Option<JsonMessage> },
    #[serde(rename = "thinking_end")]
    ThinkingEnd { content_index: Option<u32>, content: Option<String> },
    #[serde(rename = "text_start")]
    TextStart { content_index: Option<u32>, partial: Option<JsonMessage> },
    #[serde(rename = "text_delta")]
    TextDelta { delta: String, content_index: Option<u32>, partial: Option<JsonMessage> },
    #[serde(rename = "text_end")]
    TextEnd { content_index: Option<u32>, content: Option<String> },
    #[serde(rename = "tool_start")]
    ToolStart {
        tool_name: Option<String>,
        #[serde(rename = "toolCallId")]
        tool_call_id: Option<String>,
        #[serde(rename = "toolCall")]
        tool_call: Option<ToolCallInfo>,
        partial: Option<JsonMessage>,
    },
    #[serde(rename = "tool_update")]
    ToolUpdate {
        #[serde(rename = "toolCallId")]
        tool_call_id: Option<String>,
        output: Option<String>,
        partial: Option<JsonMessage>,
    },
    #[serde(rename = "tool_end")]
    ToolEnd {
        #[serde(rename = "toolCallId")]
        tool_call_id: Option<String>,
        #[serde(rename = "is_error")]
        is_error: Option<bool>,
        partial: Option<JsonMessage>,
    },
    /// Catch-all for unknown assistant events.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) struct ToolCallInfo {
    name: Option<String>,
    #[serde(rename = "toolCallId")]
    tool_call_id: Option<String>,
}

/// The main argument of a tool call: the full command of `bash`, the path of
/// `read`. Line breaks are kept, so the chat shows the command as it is.
pub(crate) fn tool_summary(tool_name: &str, args: Option<&serde_json::Value>) -> Option<String> {
    let args = args?;
    let key = match tool_name {
        "bash" => "command",
        "read" | "write" | "edit" => "path",
        "grep" | "glob" => "pattern",
        _ => "",
    };
    let named = args.get(key).and_then(serde_json::Value::as_str);
    // Unknown tools still say something: their first string argument.
    let first = || args.as_object()?.values().find_map(serde_json::Value::as_str);
    let text = named.or_else(first)?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// Text blocks of an assistant message; `None` when it carries no text.
pub(crate) fn message_text(message: &JsonMessage) -> Option<String> {
    let items = message.content.as_ref()?.as_array()?;
    let text: String = items
        .iter()
        .filter(|item| item.get("type").and_then(|kind| kind.as_str()) == Some("text"))
        .filter_map(|item| item.get("text").and_then(|text| text.as_str()))
        .collect();
    (!text.is_empty()).then_some(text)
}

/// Provider failure carried by an assistant message.
pub(crate) fn message_error(message: &JsonMessage) -> Option<String> {
    if message.role.as_deref() != Some("assistant")
        || message.stop_reason.as_deref() != Some("error")
    {
        return None;
    }
    let error = message
        .error_message
        .as_deref()
        .map(str::trim)
        .filter(|error| !error.is_empty())
        .unwrap_or("pi assistant turn failed without an error message");
    Some(error.to_string())
}

/// Extract the text of a pi tool result or partial result.
pub(crate) fn tool_result_text(value: &serde_json::Value) -> Option<String> {
    if let Some(items) = value.get("content").and_then(|c| c.as_array()) {
        let text: String = items
            .iter()
            .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            return Some(text);
        }
    }
    value
        .get("structuredContent")
        .and_then(|s| s.get("output"))
        .and_then(|o| o.as_str())
        .map(|s| s.to_string())
}

#[derive(Default)]
struct ToolOutputState {
    streamed: String,
    sent: usize,
}

#[derive(Default)]
pub(crate) struct ToolOutputTracker {
    outputs: HashMap<String, ToolOutputState>,
}

impl ToolOutputTracker {
    /// Return only the new suffix of a cumulative tool output snapshot.
    /// A non-prefix update is treated as a delta and appended to the stream.
    /// Only newline-terminated lines are emitted; the unfinished tail waits
    /// until a later snapshot completes it or `finish` flushes it.
    pub(crate) fn update(&mut self, tool_call_id: &str, text: &str) -> Option<String> {
        let state = self
            .outputs
            .entry(tool_call_id.to_string())
            .or_default();
        if let Some(suffix) = text.strip_prefix(state.streamed.as_str()) {
            if suffix.is_empty() {
                return None;
            }
            state.streamed.push_str(suffix);
        } else {
            state.streamed.push_str(text);
        }
        let ready_end = state.sent
            + state.streamed[state.sent..]
                .rfind('\n')
                .map(|position| position + 1)?;
        let ready = state.streamed[state.sent..ready_end].to_string();
        state.sent = ready_end;
        Some(ready)
    }

    pub(crate) fn finish(&mut self, tool_call_id: &str, text: Option<&str>) -> Option<String> {
        let mut output = text.and_then(|text| self.update(tool_call_id, text));
        if let Some(state) = self.outputs.remove(tool_call_id)
            && state.sent < state.streamed.len()
        {
            let pending = state.streamed[state.sent..].to_string();
            match &mut output {
                Some(output) => output.push_str(&pending),
                None => output = Some(pending),
            }
        }
        output
    }

    pub(crate) fn drain_pending(&mut self) -> Vec<(String, String)> {
        let outputs = std::mem::take(&mut self.outputs);
        let mut pending: Vec<(String, String)> = outputs
            .into_iter()
            .filter(|(_, state)| state.sent < state.streamed.len())
            .map(|(id, state)| (id, state.streamed[state.sent..].to_string()))
            .collect();
        pending.sort_by(|left, right| left.0.cmp(&right.0));
        pending
    }
}

/// Information about an available AI model.
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub provider: String,
    pub model: String,
    pub context_window: String,
    pub max_output: String,
    pub supports_thinking: bool,
    pub supports_images: bool,
}

impl std::fmt::Display for ModelInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

/// Parse the output of `pi --list-models`.
fn parse_model_list(output: &str) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    for line in output.lines().skip(1) {
        // Skip header line
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Split by whitespace — the format is fixed-width columns
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 6 {
            models.push(ModelInfo {
                provider: parts[0].to_string(),
                model: parts[1].to_string(),
                context_window: parts[2].to_string(),
                max_output: parts[3].to_string(),
                supports_thinking: parts[4] == "yes",
                supports_images: parts[5] == "yes",
            });
        }
    }
    models
}
impl CliSession {
    /// Create a new CLI-backed Pi session.
    pub async fn create(
        config: Arc<TgpiConfig>,
        ctx: SessionContext,
        bootstrap_session_path: Option<PathBuf>,
    ) -> Result<Self> {
        let workspace = config.workspace.clone();
        let session_id = uuid::Uuid::new_v4().to_string();

        // If we have a bootstrap session path, use it; otherwise create a new one
        let session_path = match bootstrap_session_path {
            Some(p) if p.exists() => {
                info!("using bootstrap session: path={}", p.display());
                p
            }
            _ => {
                // Create a new session directory; pi needs a session file path,
                // not the directory that holds it.
                let session_dir = dirs::data_dir()
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join("tgpi")
                    .join("sessions")
                    .join(&session_id);
                smol::fs::create_dir_all(&session_dir).await.stack()?;
                session_dir.join("session.jsonl")
            }
        };

        Ok(Self {
            config,
            ctx,
            session_path,
            workspace,
            session_id,
            model: Mutex::new(None),
            running_child: Arc::new(Mutex::new(None)),
        })
    }

    /// Check if the `pi` CLI is available on PATH.
    pub fn pi_cli_available() -> bool {
        which::which("pi").is_ok()
    }

    /// Run a pi CLI command and report process failures consistently.
    async fn run_pi(args: &[&str]) -> Result<std::process::Output> {
        let command = format!("pi {}", args.join(" "));
        let output = process_utils::command(Path::new("pi"))
            .args(args.iter().copied())
            .output()
            .await
            .stack_err(format!("failed to run {command}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(pi_process(format!("{command} failed: {stderr}")));
        }
        Ok(output)
    }

    /// List available models from `pi --list-models`.
    pub async fn list_models() -> Result<Vec<ModelInfo>> {
        let output = Self::run_pi(&["--list-models"]).await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let models = parse_model_list(&stdout);
        Ok(models)
    }

    /// Force-refresh pi's model catalogs, then read the refreshed list.
    pub async fn refresh_models() -> Result<Vec<ModelInfo>> {
        Self::run_pi(&["update", "--models"]).await?;
        Self::list_models().await
    }
    /// Execute a streaming prompt, parsing JSON events line by line.
    async fn execute_streaming(
        &self,
        args: Vec<String>,
        tx: &mpsc::Sender<PiEvent>,
    ) -> Result<PromptResponse> {
        let pi_bin = which::which("pi").stack_err("`pi` CLI not found on PATH")?;
        self.execute_streaming_with_program(&pi_bin, args, tx).await
    }

    async fn execute_streaming_with_program(
        &self,
        pi_bin: &Path,
        args: Vec<String>,
        tx: &mpsc::Sender<PiEvent>,
    ) -> Result<PromptResponse> {
        info!("spawning pi CLI in streaming mode: session_id={} args={:?}", self.session_id, args);

        let mut cmd = process_utils::command(pi_bin);
        cmd.args(&args)
            .current_dir(&self.workspace)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("PI_SESSION_PATH", &self.session_path);

        let model_guard = self.model.lock().await.clone();
        if let Some(ref m) = model_guard {
            cmd.env("PI_MODEL", m);
        }

        let child = cmd.spawn().stack_err(crate::error::PiProcessError(
            "failed to spawn pi".to_string(),
        ))?;

        // Store the child PID for abort support
        let _child_id = child.id();
        {
            let mut running = self.running_child.lock().await;
            *running = Some(child);
        }

        // Take stdout for reading
        let stdout = {
            let mut running = self.running_child.lock().await;
            running.as_mut().and_then(|c| c.stdout.take())
        };
        let _stderr = {
            let mut running = self.running_child.lock().await;
            running.as_mut().and_then(|c| c.stderr.take())
        };

        let Some(stdout) = stdout else {
            let error = pi_process("no stdout from pi");
            if let Err(cleanup_error) = self.abort().await {
                warn!("failed to clean up pi after stdout error: {cleanup_error}");
            }
            return Err(error);
        };

        // One turn may take long when it builds or tests; the limit is configurable.
        let timeout_secs = self.config.pi_timeout_secs;
        let mut tool_outputs = ToolOutputTracker::default();
        let work = async {
            // Read JSON events line by line
            let mut accumulated_text = String::new();
            // The last assistant message's own text: providers that do not stream
            // deltas put the answer only here, and the answer must not be lost.
            let mut final_text: Option<String> = None;
            let mut turn = TurnBuffer::default();
            let mut stream_error: Option<String> = None;
            let mut tokens_in: u64 = 0;
            let mut tokens_out: u64 = 0;
            let mut cost: f64 = 0.0;
            let model_name = String::new();

        let reader = BufReader::new(stdout);
        let mut lines = reader.lines();

            while let Some(line) = lines.next().await {
                let line = line.stack_err("failed to read pi output")?;
                // Skip empty lines
                if line.trim().is_empty() {
                    continue;
                }

            // Parse the JSON event
            match serde_json::from_str::<JsonEvent>(&line) {
                Ok(event) => {
                    match event {
                        JsonEvent::MessageUpdate { assistant_message_event: Some(ame) } => {
                            match ame {
                                AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                                    send_event(tx, PiEvent::ThinkingDelta { delta }).await?;
                                }
                                AssistantMessageEvent::ThinkingEnd { .. } => {
                                    send_event(tx, PiEvent::ThinkingEnd).await?;
                                }
                                AssistantMessageEvent::TextDelta { delta, .. } => {
                                    accumulated_text.push_str(&delta);
                                    turn.push_delta(&delta);
                                    send_event(tx, PiEvent::TextDelta { delta }).await?;
                                }
                                AssistantMessageEvent::ToolStart { tool_name, tool_call_id, .. } => {
                                    let name = tool_name.unwrap_or_else(|| "unknown".into());
                                    let id = tool_call_id.unwrap_or_else(|| "unknown".into());
                                    send_event(tx, PiEvent::ToolStart {
                                        tool_name: name,
                                        tool_call_id: id,
                                        summary: None,
                                    }).await?;
                                }
                                AssistantMessageEvent::ToolEnd { tool_call_id, .. } => {
                                    let id = tool_call_id.unwrap_or_else(|| "unknown".into());
                                    send_event(tx, PiEvent::ToolEnd {
                                        tool_call_id: id,
                                        is_error: None,
                                        duration_ms: None,
                                    }).await?;
                                }
                                _ => {
                                    // thinking_start, thinking_end, text_start, text_end,
                                    // tool_update, unknown — skip for now
                                }
                            }
                        }
                        JsonEvent::MessageUpdate { assistant_message_event: None } => {
                            // No assistant event — ignore
                        }
                        JsonEvent::MessageEnd { message } => {
                            // Extract usage info from assistant message end
                            if let Some(usage) = &message.usage {
                                tokens_in = usage.input.unwrap_or(0);
                                tokens_out = usage.output.unwrap_or(0);
                                cost = usage.cost.as_ref().and_then(|c| c.total).unwrap_or(0.0);
                            }
                            if message.role.as_deref() == Some("assistant") {
                                stream_error = message_error(&message);
                                // A new assistant message replaces the previous one: an
                                // aborted empty message clears the fallback again.
                                final_text = message_text(&message);
                                turn.set_final_text(final_text.clone());
                            }
                        }
                        JsonEvent::TurnEnd { message } => {
                            // Extract final usage if available
                            if let Some(msg) = &message {
                                if let Some(usage) = &msg.usage {
                                    tokens_in = usage.input.unwrap_or(0);
                                    tokens_out = usage.output.unwrap_or(0);
                                    cost = usage.cost.as_ref().and_then(|c| c.total).unwrap_or(0.0);
                                }
                                if msg.role.as_deref() == Some("assistant") {
                                    stream_error = message_error(msg);
                                    final_text = message_text(msg);
                                    turn.set_final_text(final_text.clone());
                                }
                            }
                            let text = turn.finish();
                            send_event(tx, PiEvent::TurnEnd { text }).await?;
                        }
                        JsonEvent::TurnStart => {
                            turn.start();
                            send_event(tx, PiEvent::TurnStart).await?;
                        }
                        JsonEvent::ToolExecutionStart { tool_call_id, tool_name, args } => {
                            let name = tool_name.unwrap_or_else(|| "unknown".into());
                            send_event(tx, PiEvent::ToolStart {
                                summary: tool_summary(&name, args.as_ref()),
                                tool_name: name,
                                tool_call_id: tool_call_id.unwrap_or_else(|| "unknown".into()),
                            }).await?;
                        }
                        JsonEvent::ToolExecutionUpdate { tool_call_id, partial_result } => {
                            let id = tool_call_id.unwrap_or_else(|| "unknown".into());
                            if let Some(text) = partial_result.as_ref().and_then(tool_result_text)
                                && let Some(output) = tool_outputs.update(&id, &text)
                            {
                                send_event(tx, PiEvent::ToolOutput {
                                    tool_call_id: id,
                                    output,
                                    is_error: false,
                                }).await?;
                            }
                        }
                        JsonEvent::ToolExecutionEnd { tool_call_id, result, is_error, duration_ms } => {
                            let id = tool_call_id.unwrap_or_else(|| "unknown".into());
                            let final_text = result.as_ref().and_then(tool_result_text);
                            if let Some(output) = tool_outputs.finish(&id, final_text.as_deref()) {
                                send_event(tx, PiEvent::ToolOutput {
                                    tool_call_id: id.clone(),
                                    output,
                                    is_error: is_error.unwrap_or(false),
                                }).await?;
                            }
                            send_event(tx, PiEvent::ToolEnd {
                                tool_call_id: id,
                                is_error: Some(is_error.unwrap_or(false)),
                                duration_ms,
                            }).await?;
                        }
                        JsonEvent::Session { .. }
                        | JsonEvent::AgentStart
                        | JsonEvent::AgentEnd
                        | JsonEvent::MessageStart { .. } => {
                            // Lifecycle events — ignore for now
                        }
                        JsonEvent::Unknown => {
                            // Unknown event type — ignore
                        }
                    }
                }
                Err(_) => {
                    // Not a JSON event line — might be plain text output (fallback)
                    // Only accumulate if we haven't gotten any text_delta events
                    if accumulated_text.is_empty() {
                        if !accumulated_text.is_empty() {
                            accumulated_text.push('\n');
                        }
                        accumulated_text.push_str(&line);
                    }
                }
            }
        }

        // Wait for child to exit, then clear the slot on every result.
        let exit_status = wait_for_child(&self.running_child).await;
        {
            let mut running = self.running_child.lock().await;
            *running = None;
        }
        let exit_status = exit_status?;

            // Pi can exit successfully after a provider failure. Return its actual
            // error so the caller posts it instead of an empty successful answer.
            if let Some(message) = stream_error {
                error!("pi assistant turn failed: {message}");
                return Err(pi_session(message));
            }

            // If the process failed and we have no output, report error
            if !exit_status.success() && accumulated_text.is_empty() {
                error!("pi process exited with error");
                return Err(pi_process("pi process failed — check pi CLI output"));
            }

        // Send usage event
        send_event(tx, PiEvent::Usage {
            tokens_in,
            tokens_out,
            cost,
            model: model_name,
        }).await?;

        // The final message text wins: some providers stream no text deltas, and a
        // streamed message and its final copy always say the same thing.
        let answer_text = final_text
            .filter(|text| !text.is_empty())
            .unwrap_or(accumulated_text);

        // Preserve the old fallback for a process that ends mid-turn. A real
        // turn_end has already cleared the active buffer, so it cannot duplicate.
        if let Some(text) = turn.finish_active() {
            send_event(tx, PiEvent::TurnEnd { text }).await?;
        }

        info!("streaming complete: text_len={} tokens_in={} tokens_out={}", answer_text.len(), tokens_in, tokens_out);

            Ok(PromptResponse {
                text: answer_text,
                tool_calls: vec![],
            })
        };

        // The timeout branch drops the work future, then kills and reaps only
        // the child owned by this session. Other errors clean up below.
        let timeout = async {
            smol::Timer::after(Duration::from_secs(timeout_secs)).await;
            None
        };
        let result = match smol::future::or(async { Some(work.await) }, timeout).await {
            Some(result) => result,
            None => {
                warn!("pi process timed out, killing: session_id={} timeout_secs={}", self.session_id, timeout_secs);
                let mut running = self.running_child.lock().await;
                let cleanup = match running.as_mut() {
                    Some(child) => kill_and_reap(child).await.map(drop),
                    None => Ok(()),
                };
                *running = None;
                match cleanup {
                    Ok(()) => Err(pi_process(format!(
                        "pi process timed out after {timeout_secs}s"
                    ))),
                    Err(error) => Err(pi_process(format!(
                        "pi process timed out after {timeout_secs}s; cleanup failed: {error}"
                    ))),
                }
            }
        };
        if result.is_err()
            && self.running_child.lock().await.is_some()
            && let Err(error) = self.abort().await
        {
            warn!("failed to clean up pi after turn error: {error}");
        }
        if result.is_err() {
            let flush: Result<()> = smol::future::or(
                async {
                    for (tool_call_id, output) in tool_outputs.drain_pending() {
                        send_event(
                            tx,
                            PiEvent::ToolOutput {
                                tool_call_id,
                                output,
                                is_error: false,
                            },
                        )
                        .await?;
                    }
                    Ok(())
                },
                async {
                    smol::Timer::after(TERMINAL_FLUSH_TIMEOUT).await;
                    Err(pi_session("terminal tool output flush timed out"))
                },
            )
            .await;
            if let Err(error) = flush {
                warn!("failed to flush terminal tool output: {error}");
            }
        }
        result
    }
}

async fn wait_for_child(running: &Mutex<Option<Child>>) -> Result<ExitStatus> {
    let mut running = running.lock().await;
    let Some(ref mut child) = *running else {
        return Err(pi_process("child process disappeared".to_string()));
    };
    let waited = smol::future::or(
        async { Some(child.status().await) },
        async {
            smol::Timer::after(CHILD_STOP_GRACE).await;
            None
        },
    )
    .await;
    match waited {
        Some(status) => {
            status.stack_err(crate::error::PiProcessError("pi process error".to_string()))
        }
        None => {
            warn!("pi did not exit after stdout EOF; killing its own child");
            kill_and_reap(child).await
        }
    }
}

async fn kill_and_reap(child: &mut Child) -> Result<ExitStatus> {
    process_utils::kill(child).stack_err(crate::error::PiProcessError(
        "failed to kill pi process tree".to_string(),
    ))?;
    let waited = smol::future::or(async { Some(child.status().await) }, async {
        smol::Timer::after(CHILD_STOP_GRACE).await;
        None
    })
    .await;
    match waited {
        Some(status) => {
            status.stack_err(crate::error::PiProcessError("pi process error".to_string()))
        }
        None => Err(pi_process("pi did not exit after kill".to_string())),
    }
}

async fn read_selected_model(model: &Mutex<Option<String>>) -> Option<String> {
    model.lock().await.clone()
}

#[async_trait::async_trait]
impl PiSession for CliSession {
    fn info(&self) -> SessionInfo {
        SessionInfo {
            session_id: self.session_id.clone(),
            session_path: self.session_path.clone(),
            workspace: self.workspace.clone(),
            model: self.model.try_lock().and_then(|g| g.clone()),
            session_name: None,
        }
    }

    /// Await the model lock so selection verification cannot mistake contention for `None`.
    async fn selected_model(&self) -> Option<String> {
        read_selected_model(&self.model).await
    }

    async fn stats(&self) -> SessionStats {
        // TODO: Parse session JSONL file for actual stats
        SessionStats {
            session_id: self.session_id.clone(),
            total_messages: 0,
            tokens_in: 0,
            tokens_out: 0,
            cost: 0.0,
        }
    }

    async fn prompt(&self, text: &str) -> Result<PromptResponse> {
        let (tx, _rx) = mpsc::unbounded();
        let args = vec![
            "--mode".to_string(), "json".to_string(),
            "--print".to_string(),
            "--session".to_string(), self.session_path.display().to_string(),
            "--continue".to_string(),
            text.to_string(),
        ];
        self.execute_streaming(args, &tx).await
    }

    async fn prompt_gated(
        &self,
        _text: &str,
        _gate: &PromptGate,
    ) -> Result<PromptResponse> {
        Err(pi_session(
            "gated prompts require a persistent RPC session".to_string(),
        ))
    }

    async fn prompt_with_images(&self, text: &str, images: &[PathBuf]) -> Result<PromptResponse> {
        if images.is_empty() {
            return self.prompt(text).await;
        }

        // Image arguments are prepared before the submission gate below.

        let (tx, _rx) = mpsc::unbounded();

        // Build args with @file syntax for images
        let mut args = vec![
            "--mode".to_string(), "json".to_string(),
            "--print".to_string(),
            "--session".to_string(), self.session_path.display().to_string(),
            "--continue".to_string(),
        ];
        for img in images {
            args.push(format!("@{}", img.display()));
        }
        args.push(text.to_string());

        self.execute_streaming(args, &tx).await
    }

    async fn prompt_with_images_gated(
        &self,
        _text: &str,
        _images: &[PathBuf],
        _gate: &PromptGate,
    ) -> Result<PromptResponse> {
        Err(pi_session(
            "gated prompts require a persistent RPC session".to_string(),
        ))
    }

    async fn prompt_streaming(
        &self,
        text: &str,
        tx: mpsc::Sender<PiEvent>,
    ) -> Result<PromptResponse> {
        let args = vec![
            "--mode".to_string(), "json".to_string(),
            "--print".to_string(),
            "--session".to_string(), self.session_path.display().to_string(),
            "--continue".to_string(),
            text.to_string(),
        ];
        self.execute_streaming(args, &tx).await
    }

    async fn prompt_streaming_gated(
        &self,
        _text: &str,
        _tx: mpsc::Sender<PiEvent>,
        _gate: &PromptGate,
    ) -> Result<PromptResponse> {
        Err(pi_session(
            "gated prompts require a persistent RPC session".to_string(),
        ))
    }

    async fn steer(&self, _text: &str, _images: &[PathBuf]) -> Result<()> {
        Err(pi_session(
            "steering requires a persistent RPC session".to_string(),
        ))
    }

    async fn is_running(&self) -> Result<bool> {
        Ok(self.running_child.lock().await.is_some())
    }

    async fn abort(&self) -> Result<()> {
        let mut running = self.running_child.lock().await;
        let Some(child) = running.as_mut() else {
            warn!("abort called but no running process");
            return Ok(());
        };
        let pid = child.id();
        info!("stopping pi process tree: pid={}", pid);
        if let Err(error) = process_utils::terminate(child) {
            warn!("failed to signal pi process tree: {error}");
        }
        // Wait for pi to go: it writes the aborted turn to the session file before
        // it exits, and the caller appends the note the next turn reads.
        let waited = smol::future::or(
            async { Some(child.status().await) },
            async {
                smol::Timer::after(Duration::from_secs(10)).await;
                None
            },
        )
        .await;
        let result = match waited {
            Some(status) => match status {
                Ok(status) => {
                    info!("pi process exited after abort: status={status}");
                    Ok(())
                }
                Err(error) => Err(pi_process(format!("pi process error: {error}"))),
            },
            None => {
                warn!("pi did not exit within 10s after SIGTERM; killing its own child");
                match kill_and_reap(child).await {
                    Ok(_) => Err(pi_process(
                        "pi did not exit within 10s after SIGTERM".to_string(),
                    )),
                    Err(error) => Err(pi_process(format!(
                        "pi did not exit within 10s after SIGTERM; cleanup failed: {error}"
                    ))),
                }
            }
        };
        *running = None;
        result
    }

    async fn set_model(&self, model: &str) -> Result<()> {
        let mut guard = self.model.lock().await;
        *guard = Some(model.to_string());
        info!("model set: model={}", model);
        Ok(())
    }

    async fn dispose(&self) -> Result<()> {
        info!("disposing session: session_id={}", self.session_id);
        self.abort().await
    }
}

#[cfg(test)]
mod process_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tracker_waits_for_the_complete_line_before_emitting() {
        let mut tracker = ToolOutputTracker::default();
        assert_eq!(tracker.update("call", "progress 1"), None);
        assert_eq!(tracker.update("call", "progress 10"), None);
        assert_eq!(
            tracker.finish("call", Some("progress 10")).as_deref(),
            Some("progress 10")
        );
        assert_eq!(tracker.finish("call", None), None);
    }

    #[test]
    fn tracker_emits_completed_lines_and_flushes_the_final_fragment() {
        let mut tracker = ToolOutputTracker::default();
        assert_eq!(
            tracker.update("call", "first\npart").as_deref(),
            Some("first\n")
        );
        assert_eq!(tracker.update("call", "first\npartial"), None);
        assert_eq!(
            tracker
                .finish("call", Some("first\npartial\nlast"))
                .as_deref(),
            Some("partial\nlast")
        );
    }

    #[test]
    fn tracker_final_newline_completes_the_pending_line_without_flushing_it_twice() {
        let mut tracker = ToolOutputTracker::default();
        assert_eq!(
            tracker.update("call", "line\npart").as_deref(),
            Some("line\n")
        );
        assert_eq!(
            tracker.finish("call", Some("line\npart2\n")).as_deref(),
            Some("part2\n")
        );
    }

    #[test]
    fn tracker_drain_pending_flushes_unfinished_fragments_and_clears() {
        let mut tracker = ToolOutputTracker::default();
        assert_eq!(
            tracker.update("b", "done\nb-tail").as_deref(),
            Some("done\n")
        );
        assert_eq!(tracker.update("a", "a-tail"), None);
        assert_eq!(tracker.update("full", "complete\n").as_deref(), Some("complete\n"));
        assert_eq!(
            tracker.drain_pending(),
            vec![
                ("a".to_string(), "a-tail".to_string()),
                ("b".to_string(), "b-tail".to_string())
            ]
        );
        assert!(tracker.drain_pending().is_empty());
    }

    #[test]
    fn test_message_text_reads_only_text_blocks() {
        let message: JsonMessage = serde_json::from_value(json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "the "},
                {"type": "text", "text": "answer"},
            ]
        }))
        .expect("message");
        assert_eq!(message_text(&message).as_deref(), Some("the answer"));

        let tool_only: JsonMessage = serde_json::from_value(json!({
            "role": "assistant",
            "content": [{"type": "toolCall", "name": "bash"}]
        }))
        .expect("message");
        assert_eq!(message_text(&tool_only), None);
    }

    #[test]
    fn test_message_error_reads_provider_failure() {
        let message: JsonMessage = serde_json::from_value(json!({
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": "Mistral API error (402): spending limit reached"
        }))
        .expect("message");
        assert_eq!(
            message_error(&message).as_deref(),
            Some("Mistral API error (402): spending limit reached")
        );
    }

    #[test]
    fn test_message_error_ignores_other_stop_reasons() {
        let message: JsonMessage = serde_json::from_value(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "done"}],
            "stopReason": "stop"
        }))
        .expect("message");
        assert_eq!(message_error(&message), None);
    }

    #[test]
    fn test_summary_names_the_command_or_path() {
        assert_eq!(
            tool_summary("bash", Some(&json!({"command": "cargo test"}))).as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            tool_summary("read", Some(&json!({"path": "src/main.rs"}))).as_deref(),
            Some("src/main.rs")
        );
    }

    #[test]
    fn test_summary_keeps_a_multi_line_command() {
        let args = json!({"command": "cd /tmp &&\n  ls -l\n  make"});
        assert_eq!(
            tool_summary("bash", Some(&args)).as_deref(),
            Some("cd /tmp &&\n  ls -l\n  make")
        );
    }

    #[test]
    fn test_summary_keeps_the_whole_command() {
        let command = "x".repeat(400);
        let args = json!({"command": command});
        let summary = tool_summary("bash", Some(&args)).expect("summary");
        assert_eq!(summary, command);
    }

    #[test]
    fn test_summary_falls_back_to_the_first_string_argument() {
        let args = json!({"url": "https://example.com", "depth": 2});
        assert_eq!(
            tool_summary("fetch", Some(&args)).as_deref(),
            Some("https://example.com")
        );
        assert_eq!(tool_summary("fetch", None), None);
        assert_eq!(tool_summary("fetch", Some(&json!({"depth": 2}))), None);
    }

    #[test]
    fn selected_model_waits_for_the_lock() {
        smol::block_on(async {
            let model = Arc::new(Mutex::new(Some("before".to_string())));
            let mut guard = model.lock().await;
            let reader = {
                let model = model.clone();
                smol::spawn(async move { read_selected_model(&model).await })
            };

            smol::Timer::after(Duration::from_millis(10)).await;
            *guard = Some("after".to_string());
            drop(guard);
            assert_eq!(reader.await, Some("after".to_string()));
        });
    }
}
