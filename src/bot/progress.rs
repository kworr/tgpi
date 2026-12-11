//! The progress line of a streaming answer: what the running tool does.
//!
//! One line per tool call, so a long `bash` never leaves the chat on a bare
//! "🔧 bash..." with nothing to say what is running. `pi.tool_verbosity` decides how
//! much of that line the chat sees, and a failed call always carries its output.

use crate::config::ToolVerbosity;
use crate::format::{escape_html, markdown_to_telegram_html};

/// Longest output line kept for the tail.
const TAIL_LINE_LIMIT: usize = 120;
/// How many output lines the tail keeps.
const TAIL_LINES: usize = 5;
/// Longest argument summary shown after the tool name.
const SUMMARY_LIMIT: usize = 100;

/// A tool call as the progress line shows it.
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Main argument of the call: the command of `bash`, the path of `read`.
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

/// The line of one tool call, `None` when the verbosity hides it.
pub fn tool_line(verbosity: ToolVerbosity, call: &ToolCall, tail: &[String]) -> Option<String> {
    if verbosity == ToolVerbosity::None {
        return None;
    }
    if verbosity == ToolVerbosity::ErrorsOnly && call.is_error != Some(true) {
        return None;
    }

    let icon = match call.is_error {
        None => "🔧",
        Some(true) => "❌",
        Some(false) => "✅",
    };
    let mut line = format!("{icon} <i>{}</i>", escape_html(&call.name));
    if let Some(summary) = &call.summary {
        let summary: String = summary.trim().chars().take(SUMMARY_LIMIT).collect();
        if !summary.is_empty() {
            line.push_str(&format!(" · <code>{}</code>", escape_html(&summary)));
        }
    }
    if let Some(duration_ms) = call.duration_ms {
        line.push_str(&format!(" · {:.1}s", duration_ms as f64 / 1000.0));
    }
    // `all` keeps the output tail; a failure shows it at any verbosity.
    if !tail.is_empty() && (verbosity == ToolVerbosity::All || call.is_error == Some(true)) {
        line.push_str("\n<pre>");
        for (index, output) in tail.iter().enumerate() {
            if index > 0 {
                line.push('\n');
            }
            line.push_str(&escape_html(output));
        }
        line.push_str("</pre>");
    }
    Some(line)
}

/// The whole streaming message: the answer so far and the tool line under it.
pub fn message(accumulated: &str, tool: Option<&str>) -> String {
    let text = markdown_to_telegram_html(accumulated);
    let text = text.trim_end();
    match (text.is_empty(), tool) {
        (true, Some(tool)) => tool.to_string(),
        (true, None) => "<b>Pi:</b> 🔄".to_string(),
        (false, Some(tool)) => format!("<b>Pi:</b> 🔄\n{text}\n\n{tool}"),
        (false, None) => format!("<b>Pi:</b> 🔄\n{text}"),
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
    fn test_running_call_shows_the_command() {
        let line = tool_line(
            ToolVerbosity::Summary,
            &call("bash", Some("grep -in telepi /var/log/messages")),
            &[],
        );
        assert_eq!(
            line.as_deref(),
            Some("🔧 <i>bash</i> · <code>grep -in telepi /var/log/messages</code>")
        );
    }

    #[test]
    fn test_finished_call_shows_the_duration() {
        let mut call = call("read", Some("src/main.rs"));
        call.is_error = Some(false);
        call.duration_ms = Some(1_240);
        assert_eq!(
            tool_line(ToolVerbosity::Summary, &call, &[]).as_deref(),
            Some("✅ <i>read</i> · <code>src/main.rs</code> · 1.2s")
        );
    }

    #[test]
    fn test_none_hides_every_call() {
        assert_eq!(
            tool_line(ToolVerbosity::None, &call("bash", Some("ls")), &[]),
            None
        );
    }

    #[test]
    fn test_errors_only_hides_a_healthy_call() {
        let mut call = call("bash", Some("ls"));
        call.is_error = Some(false);
        assert_eq!(tool_line(ToolVerbosity::ErrorsOnly, &call, &[]), None);
        call.is_error = Some(true);
        assert!(tool_line(ToolVerbosity::ErrorsOnly, &call, &[]).is_some());
    }

    #[test]
    fn test_a_failure_shows_its_output_tail() {
        let mut call = call("bash", Some("false"));
        call.is_error = Some(true);
        let tail = vec!["exit status 1".to_string()];
        assert_eq!(
            tool_line(ToolVerbosity::Summary, &call, &tail).as_deref(),
            Some("❌ <i>bash</i> · <code>false</code>\n<pre>exit status 1</pre>")
        );
    }

    #[test]
    fn test_output_tail_belongs_to_all() {
        let call = call("bash", Some("make"));
        let tail = vec!["line".to_string()];
        assert!(!tool_line(ToolVerbosity::Summary, &call, &tail)
            .expect("line")
            .contains("<pre>"));
        assert!(tool_line(ToolVerbosity::All, &call, &tail)
            .expect("line")
            .contains("<pre>line</pre>"));
    }

    #[test]
    fn test_summary_is_escaped_and_cut() {
        let long = "a".repeat(400);
        let line = tool_line(ToolVerbosity::Summary, &call("bash", Some(&long)), &[])
            .expect("line");
        assert!(line.contains(&"a".repeat(SUMMARY_LIMIT)));
        assert!(!line.contains(&"a".repeat(SUMMARY_LIMIT + 1)));
        assert!(tool_line(ToolVerbosity::Summary, &call("bash", Some("a < b && c")), &[])
            .expect("line")
            .contains("a &lt; b &amp;&amp; c"));
    }

    #[test]
    fn test_message_shows_text_and_tool_line() {
        assert_eq!(message("", None), "<b>Pi:</b> 🔄");
        assert_eq!(message("  ", Some("🔧 x")), "🔧 x");
        assert_eq!(message("hi", None), "<b>Pi:</b> 🔄\nhi");
        assert_eq!(
            message("hi", Some("🔧 x")),
            "<b>Pi:</b> 🔄\nhi\n\n🔧 x"
        );
    }

    #[test]
    fn test_tail_keeps_the_last_lines_and_cuts_wide_ones() {
        let mut tail = Vec::new();
        push_tail(&mut tail, "one\n\ntwo");
        assert_eq!(tail, vec!["one", "two"]);

        let wide = "x".repeat(TAIL_LINE_LIMIT + 50);
        push_tail(&mut tail, &wide);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[2].len(), TAIL_LINE_LIMIT);

        push_tail(&mut tail, "three\nfour\nfive\nsix");
        assert_eq!(tail.len(), TAIL_LINES);
        assert_eq!(tail.first().map(String::len), Some(TAIL_LINE_LIMIT));
        assert_eq!(tail.last().map(String::as_str), Some("six"));
    }
}
