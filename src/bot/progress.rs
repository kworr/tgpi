//! Tool-call state shared by the turn transcript and its restored state.
//!
//! Rich turn rendering lives in `turn.rs`; this module only describes a tool
//! call, its visibility and its output tail.

use crate::config::ToolVerbosity;

/// Longest output line kept for the tail.
const TAIL_LINE_LIMIT: usize = 120;
/// How many output lines the tail keeps.
const TAIL_LINES: usize = 5;

/// A tool call as the chat shows it.
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Main argument of the call: the full command of `bash`, the path of `read`.
    pub summary: Option<String>,
    /// `None` while it runs, then whether it failed.
    pub is_error: Option<bool>,
    pub duration_ms: Option<u64>,
}

impl ToolCall {
    /// A call that has just been announced.
    pub fn new(id: String, name: String, summary: Option<String>) -> Self {
        Self {
            id,
            name,
            summary,
            is_error: None,
            duration_ms: None,
        }
    }
}

/// Whether the verbosity shows this call at all.
pub fn is_visible(verbosity: ToolVerbosity, call: &ToolCall) -> bool {
    match verbosity {
        ToolVerbosity::None => false,
        ToolVerbosity::ErrorsOnly => call.is_error == Some(true),
        ToolVerbosity::Summary | ToolVerbosity::All => true,
    }
}

/// Collect the output of a tool call, keeping the last [`TAIL_LINES`] lines.
pub fn push_tail(tail: &mut Vec<String>, output: &str) {
    for line in output.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        tail.push(line.chars().take(TAIL_LINE_LIMIT).collect());
    }
    let excess = tail.len().saturating_sub(TAIL_LINES);
    if excess > 0 {
        tail.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, summary: Option<&str>) -> ToolCall {
        ToolCall::new("c1".into(), name.into(), summary.map(str::to_string))
    }

    #[test]
    fn test_none_hides_every_call() {
        let running = call("bash", Some("ls"));
        assert!(!is_visible(ToolVerbosity::None, &running));
        let mut failed = running.clone();
        failed.is_error = Some(true);
        assert!(!is_visible(ToolVerbosity::None, &failed));
    }

    #[test]
    fn test_errors_only_hides_a_healthy_call() {
        let running = call("bash", Some("ls"));
        assert!(!is_visible(ToolVerbosity::ErrorsOnly, &running));
        let mut healthy = running.clone();
        healthy.is_error = Some(false);
        assert!(!is_visible(ToolVerbosity::ErrorsOnly, &healthy));
        let mut failed = running;
        failed.is_error = Some(true);
        assert!(is_visible(ToolVerbosity::ErrorsOnly, &failed));
    }

    #[test]
    fn test_summary_and_all_show_running_calls() {
        let running = call("bash", Some("ls"));
        assert!(is_visible(ToolVerbosity::Summary, &running));
        assert!(is_visible(ToolVerbosity::All, &running));
    }

    #[test]
    fn test_tail_keeps_the_last_lines_and_cuts_wide_ones() {
        let mut tail = Vec::new();
        for index in 0..8 {
            push_tail(&mut tail, &format!("line {index}"));
        }
        push_tail(&mut tail, &"x".repeat(TAIL_LINE_LIMIT + 50));
        assert_eq!(tail.len(), TAIL_LINES);
        assert_eq!(tail[0], "line 4");
        assert_eq!(tail[4], "x".repeat(TAIL_LINE_LIMIT));
    }
}
