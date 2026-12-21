use std::path::PathBuf;
use smol::channel as mpsc;

/// Identifies a Telegram chat context that owns a Pi session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionContext {
    pub chat_id: i64,
    pub message_thread_id: Option<i32>,
}

impl std::fmt::Display for SessionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.message_thread_id {
            Some(tid) => write!(f, "{}::{}", self.chat_id, tid),
            None => write!(f, "{}", self.chat_id),
        }
    }
}

/// Metadata about a Pi session.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub session_path: PathBuf,
    pub workspace: PathBuf,
    pub model: Option<String>,
    pub session_name: Option<String>,
}

/// A response from a Pi prompt.
#[derive(Debug, Clone)]
pub struct PromptResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCallRecord>,
}

/// Record of a tool call during prompt execution.
#[derive(Debug, Clone)]
pub struct ToolCallRecord {
    pub tool_name: String,
    pub tool_call_id: String,
    pub output: Option<String>,
    pub is_error: bool,
}

/// Session statistics.
#[derive(Debug, Clone)]
pub struct SessionStats {
    pub session_id: String,
    pub total_messages: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost: f64,
}

/// Answer text belonging to one Pi turn.
#[derive(Debug, Default)]
pub(crate) struct TurnBuffer {
    deltas: String,
    final_text: Option<String>,
    active: bool,
}

impl TurnBuffer {
    pub(crate) fn start(&mut self) {
        *self = Self {
            active: true,
            ..Self::default()
        };
    }

    pub(crate) fn push_delta(&mut self, delta: &str) {
        self.deltas.push_str(delta);
    }

    pub(crate) fn set_final_text(&mut self, text: Option<String>) {
        self.final_text = text;
    }

    pub(crate) fn finish(&mut self) -> String {
        self.active = false;
        let deltas = std::mem::take(&mut self.deltas);
        self.final_text
            .take()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(deltas)
    }

    pub(crate) fn finish_active(&mut self) -> Option<String> {
        self.active.then(|| self.finish())
    }

    pub(crate) fn take_partial(&mut self) -> String {
        self.active = false;
        self.final_text = None;
        std::mem::take(&mut self.deltas)
    }
}

/// Events emitted during streaming prompt execution.
#[derive(Debug, Clone)]
pub enum PiEvent {
    /// Thinking/reasoning content (streaming delta).
    ThinkingDelta { delta: String },
    /// The current reasoning block ended; post what was accumulated.
    ThinkingEnd,
    /// A new assistant turn started; answer text from earlier turns is complete.
    TurnStart,
    /// Text content (streaming delta).
    TextDelta { delta: String },
    /// A tool call started; `summary` is its full main argument, when known.
    ToolStart {
        tool_name: String,
        tool_call_id: String,
        summary: Option<String>,
    },
    /// Tool call output.
    ToolOutput { tool_call_id: String, output: String, is_error: bool },
    /// A tool call ended; `is_error` is `None` when the event carries no verdict.
    ToolEnd {
        tool_call_id: String,
        is_error: Option<bool>,
        duration_ms: Option<u64>,
    },
    /// Usage statistics (emitted at end).
    Usage { tokens_in: u64, tokens_out: u64, cost: f64, model: String },
    /// Turn ended with the final accumulated text.
    TurnEnd { text: String },
    /// Error during execution.
    Error { message: String },
}

/// Trait abstracting a Pi coding agent session.
///
/// Implementations can use the Pi CLI as a subprocess, or in the future,
/// implement the Pi agent protocol directly.
// async-trait pushes a bare `#[must_use]` onto every async method it expands,
// which trips double_must_use on the boxed futures it returns.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait PiSession: Send + Sync {
    /// Get session metadata.
    fn info(&self) -> SessionInfo;

    /// Read tgpi's locally selected model, waiting for concurrent updates.
    ///
    /// This verifies tgpi's desired state, not the model used by Pi or its provider.
    async fn selected_model(&self) -> Option<String>;

    /// Get session statistics.
    async fn stats(&self) -> SessionStats;

    /// Send a text prompt and get a response (wait for completion).
    async fn prompt(&self, text: &str) -> crate::error::Result<PromptResponse>;

    /// Send a prompt with images.
    async fn prompt_with_images(
        &self,
        text: &str,
        images: &[PathBuf],
    ) -> crate::error::Result<PromptResponse>;

    /// Send a prompt and stream events via channel.
    ///
    /// The implementation sends `PiEvent`s through `tx` as they arrive.
    /// Returns the final `PromptResponse` after the turn completes.
    async fn prompt_streaming(
        &self,
        text: &str,
        tx: mpsc::Sender<PiEvent>,
    ) -> crate::error::Result<PromptResponse>;

    /// Queue user input for the active run without waiting for that run to finish.
    async fn steer(&self, text: &str, images: &[PathBuf]) -> crate::error::Result<()>;

    /// Whether Pi is actively streaming a run, rather than merely having a session.
    async fn is_running(&self) -> crate::error::Result<bool>;

    /// Abort the current running prompt.
    async fn abort(&self) -> crate::error::Result<()>;

    /// Switch the AI model.
    async fn set_model(&self, model: &str) -> crate::error::Result<()>;

    /// Dispose of the session and clean up resources.
    async fn dispose(&self) -> crate::error::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_buffer_separates_turns_around_tool_calls() {
        let mut buffer = TurnBuffer::default();
        buffer.start();
        buffer.push_delta("first ");
        buffer.push_delta("answer");
        assert_eq!(buffer.finish(), "first answer");

        // Tool events are handled independently and never append answer text.
        buffer.start();
        buffer.push_delta("second ");
        buffer.push_delta("answer");
        buffer.set_final_text(Some("final second answer".to_string()));
        assert_eq!(buffer.finish(), "final second answer");
        assert_eq!(buffer.finish_active(), None);
    }

    #[test]
    fn turn_buffer_falls_back_to_deltas_and_clears_final_text() {
        let mut buffer = TurnBuffer::default();
        buffer.start();
        buffer.push_delta("streamed answer");
        buffer.set_final_text(Some("  ".to_string()));
        assert_eq!(buffer.finish(), "streamed answer");
        assert_eq!(buffer.finish_active(), None);
    }
}
