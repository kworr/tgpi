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

    // Parakeet CoreML — macOS Apple Silicon only
    #[cfg(target_os = "macos")]
    {
        if which::which("parakeet").is_ok() {
            backends.push(VoiceBackend::Parakeet);
        }
    }

    // Sherpa-ONNX — cross-platform
    if which::which("sherpa-onnx").is_ok() || config.sherpa_onnx_model_dir.is_some() {
        backends.push(VoiceBackend::SherpaOnnx);
    }

    // OpenAI Whisper — cloud, needs API key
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
