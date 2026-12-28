use std::path::PathBuf;
use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicU8, Ordering},
};

use smol::channel as mpsc;

pub use crate::conversation::{GENERAL_THREAD_ID, ThreadId};

/// Identifies a Telegram forum topic that owns a Pi session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionContext {
    pub chat_id: i64,
    pub message_thread_id: ThreadId,
}

impl std::fmt::Display for SessionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}::{}", self.chat_id, self.message_thread_id)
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

impl PromptResponse {
    pub fn empty() -> Self {
        Self {
            text: String::new(),
            tool_calls: Vec::new(),
        }
    }
}

/// Atomic submission gate for one prompt. Cancellation only prevents a future
/// submission; once submission wins, answer and status cleanup always drains.
pub struct PromptGate {
    state: AtomicU8,
    submission_lock: Mutex<()>,
}

impl PromptGate {
    const OPEN: u8 = 0;
    const SUBMITTED: u8 = 1;
    const CANCELLED: u8 = 2;
    const SUBMITTED_CANCELLED: u8 = 3;

    pub fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::OPEN),
            submission_lock: Mutex::new(()),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, ()> {
        self.submission_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Close submission and report whether a prompt had already won the gate.
    pub fn cancel(&self) -> bool {
        let _guard = self.lock();
        match self
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| match state {
                Self::OPEN => Some(Self::CANCELLED),
                Self::SUBMITTED => Some(Self::SUBMITTED_CANCELLED),
                _ => None,
            }) {
            Ok(Self::OPEN) => false,
            Ok(Self::SUBMITTED) => true,
            Ok(_) => unreachable!("invalid prompt gate transition"),
            Err(state) => state == Self::SUBMITTED_CANCELLED,
        }
    }

    pub fn try_submit(&self) -> bool {
        self.state
            .compare_exchange(
                Self::OPEN,
                Self::SUBMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

impl Default for PromptGate {
    fn default() -> Self {
        Self::new()
    }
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
    /// A user steering message was delivered into the running turn.
    Steer,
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
    ToolOutput {
        tool_call_id: String,
        output: String,
        is_error: bool,
    },
    /// A tool call ended; `is_error` is `None` when the event carries no verdict.
    ToolEnd {
        tool_call_id: String,
        is_error: Option<bool>,
        duration_ms: Option<u64>,
    },
    /// Usage statistics (emitted at end).
    Usage {
        tokens_in: u64,
        tokens_out: u64,
        cost: f64,
        model: String,
    },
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

    /// Compact the session when its context is above the configured threshold. Called after a
    /// turn so a long working cycle is never interrupted; sessions that cannot compact keep the
    /// default no-op.
    async fn compact_if_large(&self) -> crate::error::Result<()> {
        Ok(())
    }

    /// Send a text prompt and get a response (wait for completion).
    async fn prompt(&self, text: &str) -> crate::error::Result<PromptResponse>;

    /// Submit a text prompt only when the gate is still open.
    /// Implementations must hold `gate.lock()` across the synchronous submission.
    async fn prompt_gated(
        &self,
        text: &str,
        gate: &PromptGate,
    ) -> crate::error::Result<PromptResponse>;

    /// Send a prompt with images.
    async fn prompt_with_images(
        &self,
        text: &str,
        images: &[PathBuf],
    ) -> crate::error::Result<PromptResponse>;

    /// Submit an image prompt only when the gate is still open.
    /// Implementations must hold `gate.lock()` across the synchronous submission.
    async fn prompt_with_images_gated(
        &self,
        text: &str,
        images: &[PathBuf],
        gate: &PromptGate,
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

    /// Submit a streaming prompt only when the gate is still open.
    /// Implementations must hold `gate.lock()` across the synchronous submission.
    async fn prompt_streaming_gated(
        &self,
        text: &str,
        tx: mpsc::Sender<PiEvent>,
        gate: &PromptGate,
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
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn session_context_always_displays_a_canonical_thread() {
        let general = SessionContext {
            chat_id: 10,
            message_thread_id: GENERAL_THREAD_ID,
        };
        let topic = SessionContext {
            chat_id: 10,
            message_thread_id: 20,
        };

        assert_eq!(GENERAL_THREAD_ID, 1);
        assert_eq!(general.to_string(), "10::1");
        assert_eq!(topic.to_string(), "10::20");
    }

    #[test]
    fn prompt_gate_cancel_reports_whether_submission_won() {
        let before = PromptGate::new();
        assert!(!before.cancel());
        assert!(!before.try_submit());

        let after = PromptGate::new();
        assert!(after.try_submit());
        assert!(after.cancel());
        assert!(!after.try_submit());
    }

    // The guard is intentionally held while asserting that cancellation waits.
    #[allow(clippy::await_holding_lock)]
    #[test]
    fn prompt_gate_cancel_waits_for_submission_lock() {
        smol::block_on(async {
            let gate = Arc::new(PromptGate::new());
            let guard = gate.lock();
            let other = gate.clone();
            let (done_tx, done_rx) = mpsc::bounded(1);
            let task = smol::spawn(async move {
                let submitted = other.cancel();
                done_tx
                    .send(submitted)
                    .await
                    .expect("send cancel result");
            });

            smol::Timer::after(Duration::from_millis(20)).await;
            assert!(done_rx.try_recv().is_err());
            drop(guard);
            assert!(!done_rx.recv().await.expect("cancel result"));
            task.await;
        });
    }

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
