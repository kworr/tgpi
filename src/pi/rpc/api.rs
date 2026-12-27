use stacked_errors::StackableErr;
use std::path::Path;
use std::time::{Duration, Instant};

use log::warn;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use smol::channel as mpsc;

use crate::error::{Result, pi_process, pi_session};
use crate::pi::session::PromptGate;

use super::client::RpcClient;
use super::types::{
    PromptDisposition, QueueMode, RpcImage, RpcModel, RpcSessionState,
};

const ABORT_TIMEOUT: Duration = Duration::from_secs(2);

fn decode<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).stack_err(crate::error::PiProcessError(
        "Unexpected RPC response data".to_string(),
    ))
}

fn field<T: DeserializeOwned>(data: &Value, key: &str) -> Result<T> {
    decode(data.get(key).cloned().unwrap_or(Value::Null))
}

fn cancelled(data: &Value) -> Result<bool> {
    field(data, "cancelled")
}

fn images_command(kind: &str, message: &str, images: Vec<RpcImage>) -> Value {
    let mut command = json!({"type": kind, "message": message});
    if !images.is_empty() {
        command["images"] = Value::Array(images.iter().map(RpcImage::to_value).collect());
    }
    command
}

fn remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(pi_process(
            "Timeout during clear_queue and abort".to_string(),
        ))
    } else {
        Ok(remaining)
    }
}

impl RpcClient {
    pub async fn set_steering_mode(&self, mode: QueueMode) -> Result<()> {
        self.request(json!({"type": "set_steering_mode", "mode": mode}))
            .await
            .map(drop)
    }

    pub async fn get_state(&self) -> Result<RpcSessionState> {
        decode(self.request(json!({"type": "get_state"})).await?)
    }

    pub async fn prompt(&self, message: &str, images: Vec<RpcImage>) -> Result<PromptDisposition> {
        let data = self
            .request(images_command("prompt", message, images))
            .await?;
        PromptDisposition::from_data(&data)
    }

    pub async fn prompt_gated(
        &self,
        message: &str,
        images: Vec<RpcImage>,
        gate: &PromptGate,
    ) -> Result<Option<PromptDisposition>> {
        let data = self
            .request_gated(images_command("prompt", message, images), gate)
            .await?;
        data.map(|data| PromptDisposition::from_data(&data))
            .transpose()
    }

    pub async fn steer(&self, message: &str, images: Vec<RpcImage>) -> Result<PromptDisposition> {
        let data = self
            .request(images_command("steer", message, images))
            .await?;
        PromptDisposition::from_data(&data)
    }

    pub async fn prompt_and_wait(
        &self,
        message: &str,
        images: Vec<RpcImage>,
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        let mut events = self.subscribe();
        if self.prompt(message, images).await? == PromptDisposition::Handled {
            return Ok(Vec::new());
        }
        let result = collect_until_settled(&mut events, timeout).await;
        if result.is_err()
            && let Err(error) = self.abort().await
        {
            warn!("failed to abort timed-out RPC turn: {error}");
        }
        result
    }

    pub async fn clear_queue(&self) -> Result<Value> {
        self.request(json!({"type": "clear_queue"})).await
    }

    /// Clear old steering first, then abort within Pi's documented two-second budget.
    pub async fn abort(&self) -> Result<()> {
        let deadline = Instant::now() + ABORT_TIMEOUT;
        self.request_with_timeout(json!({"type": "clear_queue"}), remaining(deadline)?)
            .await?;
        self.request_with_timeout(json!({"type": "abort"}), remaining(deadline)?)
            .await?;
        Ok(())
    }

    /// Start a fresh session. Returns whether an extension cancelled it.
    pub async fn new_session(&self, parent_session: Option<&str>) -> Result<bool> {
        let data = self
            .request(json!({
                "type": "new_session",
                "parentSession": parent_session,
            }))
            .await?;
        cancelled(&data)
    }

    /// Restore a session file. Returns whether an extension cancelled the switch.
    pub async fn switch_session(&self, session_path: &Path) -> Result<bool> {
        let path = session_path
            .to_str()
            .ok_or_else(|| pi_session("RPC session path is not valid UTF-8"))
            .stack()?;
        let data = self
            .request(json!({"type": "switch_session", "sessionPath": path}))
            .await?;
        cancelled(&data)
    }

    pub async fn set_model(&self, provider: &str, model_id: &str) -> Result<RpcModel> {
        let data = self
            .request(json!({
                "type": "set_model",
                "provider": provider,
                "modelId": model_id,
            }))
            .await?;
        decode(data)
    }

    pub async fn get_available_models(&self) -> Result<Vec<RpcModel>> {
        let data = self
            .request(json!({"type": "get_available_models"}))
            .await?;
        field(&data, "models")
    }

    pub async fn get_session_stats(&self) -> Result<Value> {
        self.request(json!({"type": "get_session_stats"})).await
    }

    /// Context tokens pi reports for the current branch; `None` while pi has no fresh usage,
    /// such as right after a compaction.
    pub async fn get_context_tokens(&self) -> Result<Option<u64>> {
        let data = self.get_session_stats().await?;
        Ok(data
            .get("contextUsage")
            .and_then(|usage| usage.get("tokens"))
            .and_then(Value::as_u64))
    }

    /// Summarize older history (`compact`). Returns the context tokens before the summary.
    pub async fn compact(&self, timeout: Duration) -> Result<u64> {
        let data = self
            .request_with_timeout(json!({"type": "compact"}), timeout)
            .await?;
        Ok(data
            .get("tokensBefore")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    pub async fn get_entries(&self, since: Option<&str>) -> Result<Value> {
        self.request(json!({"type": "get_entries", "since": since}))
            .await
    }

    pub async fn get_tree(&self) -> Result<Value> {
        self.request(json!({"type": "get_tree"})).await
    }
}

/// Collect session events through `agent_settled` under one turn deadline.
pub async fn collect_until_settled(
    events: &mut mpsc::Receiver<Value>,
    timeout: Duration,
) -> Result<Vec<Value>> {
    let deadline = Instant::now() + timeout;
    let mut collected = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let received = smol::future::or(
            async { Some(events.recv().await) },
            async {
                smol::Timer::after(remaining).await;
                None
            },
        )
        .await;
        match received {
            Some(Ok(event)) => {
                let settled = event.get("type").and_then(Value::as_str) == Some("agent_settled");
                collected.push(event);
                if settled {
                    return Ok(collected);
                }
            }
            Some(Err(_)) => {
                return Err(pi_process(
                    "RPC event stream closed before agent_settled".to_string(),
                ));
            }
            None => {
                return Err(pi_process(format!(
                    "Timeout waiting for agent_settled after {}s",
                    timeout.as_secs_f64()
                )));
            }
        }
    }
}
