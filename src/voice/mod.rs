use stacked_errors::StackableErr;
use std::path::Path;

use crate::config::TgpiConfig;
use crate::error::{Result, fail};

/// Result of a voice transcription.
#[derive(Debug, Clone)]
pub struct TranscriptionResult {
    pub text: String,
    pub backend: VoiceBackend,
    pub duration_ms: u64,
}

/// Available voice transcription backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceBackend {
    /// Parakeet CoreML — Apple Silicon only
    Parakeet,
    /// Sherpa-ONNX — cross-platform
    SherpaOnnx,
    /// OpenAI Whisper — cloud
    OpenAi,
}

impl std::fmt::Display for VoiceBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parakeet => write!(f, "parakeet"),
            Self::SherpaOnnx => write!(f, "sherpa-onnx"),
            Self::OpenAi => write!(f, "openai"),
        }
    }
}

/// Check which voice backends are available on this system.
pub fn available_backends(config: &TgpiConfig) -> Vec<VoiceBackend> {
    let mut backends = Vec::new();

    // Parakeet and Sherpa-ONNX are not implemented yet. Keep them out of
    // discovery so they cannot shadow the working OpenAI backend.
    if config.openai_api_key.is_some() {
        backends.push(VoiceBackend::OpenAi);
    }

    backends
}

/// Transcribe an audio file using the best available backend.
pub async fn transcribe(file_path: &Path, config: &TgpiConfig) -> Result<TranscriptionResult> {
    let backends = available_backends(config);
    let backend = backends
        .first()
        .copied()
        .ok_or_else(|| fail("no voice transcription backend available"))
        .stack()?;

    match backend {
        VoiceBackend::Parakeet => transcribe_parakeet(file_path).await,
        VoiceBackend::SherpaOnnx => transcribe_sherpa(file_path).await,
        VoiceBackend::OpenAi => transcribe_openai(file_path, config.openai_api_key.as_deref()).await,
    }
}

/// Transcribe using Parakeet CoreML.
async fn transcribe_parakeet(_file_path: &Path) -> Result<TranscriptionResult> {
    // TODO: Implement Parakeet CoreML transcription
    Err(fail("Parakeet transcription not yet implemented"))
}

/// Transcribe using Sherpa-ONNX.
async fn transcribe_sherpa(_file_path: &Path) -> Result<TranscriptionResult> {
    // TODO: Implement Sherpa-ONNX transcription
    Err(fail("Sherpa-ONNX transcription not yet implemented"))
}

/// Transcribe using OpenAI Whisper API.
async fn transcribe_openai(file_path: &Path, api_key: Option<&str>) -> Result<TranscriptionResult> {
    let api_key = api_key.ok_or_else(|| fail("voice.openai_api_key is not configured"))?;

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .stack_err("failed to build OpenAI HTTP client")?;

    let file_bytes = smol::fs::read(file_path).await.stack()?;
    let file_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.ogg");

    let file_part = reqwest::multipart::Part::bytes(file_bytes)
        .file_name(file_name.to_string())
        .mime_str("audio/ogg")
        .stack_err("invalid mime type")?;

    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("model", "whisper-1")
        .text("response_format", "text");

    let response = client
        .post("https://api.openai.com/v1/audio/transcriptions")
        .bearer_auth(api_key)
        .multipart(form)
        .send()
        .await
        .stack()?;

    if !response.status().is_success() {
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(error) => format!("<failed to read response body: {error}>"),
        };
        return Err(fail(format!("OpenAI Whisper API error {status}: {body}")));
    }

    let text = response.text().await.stack()?;

    Ok(TranscriptionResult {
        text,
        backend: VoiceBackend::OpenAi,
        duration_ms: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn config() -> TgpiConfig {
        TgpiConfig {
            telegram_bot_token: String::new(),
            telegram_allowed_user_ids: Vec::new(),
            workspace: PathBuf::new(),
            proxy: None,
            log_level: String::new(),
            tool_verbosity: Default::default(),
            openai_api_key: None,
            sherpa_onnx_model_dir: None,
            sherpa_onnx_num_threads: 2,
            pi_session_path: None,
            pi_timeout_secs: 30,
            pi_compact_threshold_tokens: 0,
            status_enabled: false,
            status_update_every: 8,
            status_pin: false,
            session_retention_days: 365,
            config_source: crate::config::ConfigSource::Missing,
        }
    }

    #[test]
    fn available_backends_ignores_unimplemented_sherpa_before_openai() {
        let mut config = config();
        config.sherpa_onnx_model_dir = Some(PathBuf::from("/tmp/sherpa"));
        config.openai_api_key = Some("key".to_string());
        assert_eq!(available_backends(&config), vec![VoiceBackend::OpenAi]);
    }

    #[test]
    fn sherpa_config_without_openai_has_no_available_backend() {
        let mut config = config();
        config.sherpa_onnx_model_dir = Some(PathBuf::from("/tmp/sherpa"));
        assert!(available_backends(&config).is_empty());
    }
}
