use stacked_errors::StackableErr;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Result, pi_process, pi_session};

/// How to start one persistent `pi --mode rpc` process.
#[derive(Clone, Debug)]
pub struct RpcClientOptions {
    pub program: PathBuf,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub args: Vec<String>,
    pub session_path: Option<PathBuf>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub request_timeout: Duration,
}

impl Default for RpcClientOptions {
    fn default() -> Self {
        Self {
            program: PathBuf::from("pi"),
            cwd: None,
            env: Vec::new(),
            args: Vec::new(),
            session_path: None,
            provider: None,
            model: None,
            request_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptDisposition {
    Started,
    Queued,
    Handled,
}

impl PromptDisposition {
    pub(crate) fn from_data(data: &Value) -> Result<Self> {
        match data.get("disposition").and_then(Value::as_str) {
            Some("started") => Ok(Self::Started),
            Some("queued") => Ok(Self::Queued),
            Some("handled") => Ok(Self::Handled),
            other => Err(pi_process(format!(
                "Unexpected prompt disposition: {other:?}"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

/// A validated inline image for RPC `prompt` or `steer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcImage {
    data: String,
    mime_type: String,
}

impl RpcImage {
    pub fn from_bytes(bytes: &[u8], mime_type: &str) -> Result<Self> {
        let mime_type = normalize_mime(mime_type)?;
        Ok(Self {
            data: STANDARD.encode(bytes),
            mime_type: mime_type.to_string(),
        })
    }

    pub fn from_base64(data: &str, mime_type: &str) -> Result<Self> {
        let mime_type = normalize_mime(mime_type)?;
        STANDARD
            .decode(data)
            .stack_err(crate::error::PiSessionError(
                "Invalid RPC image base64".to_string(),
            ))?;
        Ok(Self {
            data: data.to_string(),
            mime_type: mime_type.to_string(),
        })
    }

    pub fn data(&self) -> &str {
        &self.data
    }

    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    pub(crate) fn to_value(&self) -> Value {
        json!({
            "type": "image",
            "data": self.data,
            "mimeType": self.mime_type,
        })
    }
}

fn normalize_mime(mime_type: &str) -> Result<&'static str> {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Ok("image/png"),
        "image/jpeg" | "image/jpg" => Ok("image/jpeg"),
        "image/gif" => Ok("image/gif"),
        "image/webp" => Ok("image/webp"),
        _ => Err(pi_session(format!(
            "Unsupported RPC image MIME type: {mime_type}"
        ))),
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RpcModel {
    pub id: String,
    pub provider: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcSessionState {
    pub session_id: String,
    pub session_file: Option<String>,
    pub session_name: Option<String>,
    pub is_streaming: bool,
    pub model: Option<RpcModel>,
}
