//! Streaming messages: the answer, the reasoning and the tool calls.
//!
//! Each part is its own Telegram message. The answer is posted in pieces, one
//! message per piece, and never edited afterwards; a reasoning block becomes an
//! expandable blockquote, so Telegram folds it; a tool call becomes a
//! notification with its full command.
//! `pi.tool_verbosity` decides how much of a tool call the chat sees, and a
//! failed call always carries its output.

use crate::bot::transport::TELEGRAM_MESSAGE_LIMIT;
use crate::config::ToolVerbosity;
use crate::format::{escape_html, markdown_to_telegram_html};

/// Longest output line kept for the tail.
const TAIL_LINE_LIMIT: usize = 120;
/// How many output lines the tail keeps.
const TAIL_LINES: usize = 5;
/// Longest escaped command chunk: the header and the output tail need the rest.
const COMMAND_CHUNK: usize = 3000;
/// Longest escaped reasoning chunk: the blockquote tags need the rest.
const THINKING_CHUNK: usize = 3500;
/// Smallest piece of the streamed answer posted as its own message.
pub const TEXT_CHUNK_MIN: usize = 300;
/// Largest piece of the streamed answer: one post stays below the Telegram limit.
pub const TEXT_CHUNK_MAX: usize = 3500;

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

/// The header line: status icon, tool name and duration.
pub fn tool_header(call: &ToolCall) -> String {
    let icon = match call.is_error {
        None => "🔧",
        Some(true) => "❌",
        Some(false) => "✅",
    };
    let mut line = format!("{icon} <b>{}</b>", escape_html(&call.name));
    if let Some(duration_ms) = call.duration_ms {
        line.push_str(&format!(" · {:.1}s", duration_ms as f64 / 1000.0));
    }
    line
}

/// One tool notification: header, a command chunk and the output tail.
///
/// `command` is the first chunk of [`command_chunks`]; the other chunks go out
/// as separate [`command_message`]s, so a long command stays whole.
pub fn tool_message(
    call: &ToolCall,
    command: Option<&str>,
    tail: &[String],
    verbosity: ToolVerbosity,
) -> String {
    let mut message = tool_header(call);
    if let Some(command) = command.map(str::trim).filter(|text| !text.is_empty()) {
        message.push_str(&format!("\n<pre>{}</pre>", escape_html(command)));
    }
    // `all` keeps the output tail; a failure shows it at any verbosity.
    if !tail.is_empty() && (verbosity == ToolVerbosity::All || call.is_error == Some(true)) {
        let tail_html = format!("\n<pre>{}</pre>", escape_html(&tail.join("\n")));
        if message.len() + tail_html.len() <= TELEGRAM_MESSAGE_LIMIT {
            message.push_str(&tail_html);
        }
    }
    message
}

/// A continuation message for a command too long for one notification.
pub fn command_message(command: &str) -> String {
    format!("<pre>{}</pre>", escape_html(command))
}

/// Split the full command into chunks that fit one message once escaped.
pub fn command_chunks(command: Option<&str>) -> Vec<String> {
    let Some(command) = command.map(str::trim).filter(|text| !text.is_empty()) else {
        return Vec::new();
    };
    split_escaped(command, COMMAND_CHUNK)
}

/// Each reasoning chunk as an expandable blockquote: Telegram folds a long one.
pub fn thinking_messages(text: &str) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    split_escaped(text, THINKING_CHUNK)
        .into_iter()
        .map(|chunk| format!("<blockquote expandable>{}</blockquote>", escape_html(&chunk)))
        .collect()
}

/// The streamed answer, formatted for Telegram.
pub fn answer_body(accumulated: &str) -> String {
    markdown_to_telegram_html(accumulated).trim_end().to_string()
}

/// Cut the next piece of the streamed answer to post.
///
/// A piece ends at a paragraph break, or at a line break once the buffer grows
/// past [`TEXT_CHUNK_MAX`]. A buffer below [`TEXT_CHUNK_MIN`] stays whole, so a
/// stream does not become one message per token.
pub fn take_text_chunk(buffer: &mut String) -> Option<String> {
    if buffer.len() < TEXT_CHUNK_MIN {
        return None;
    }
    let limit = floor_boundary(buffer, TEXT_CHUNK_MAX);
    let prefix = &buffer[..limit];
    let cut = prefix
        .rfind("\n\n")
        .map(|index| index + 2)
        .filter(|&cut| cut >= TEXT_CHUNK_MIN)
        .or_else(|| {
            (buffer.len() > TEXT_CHUNK_MAX).then(|| {
                prefix
                    .rfind('\n')
                    .map(|index| index + 1)
                    .filter(|&cut| cut >= TEXT_CHUNK_MIN)
                    .unwrap_or(limit)
            })
        })?;
    Some(buffer.drain(..cut).collect())
}

/// Largest index below `limit` that is a character boundary.
fn floor_boundary(text: &str, limit: usize) -> usize {
    let mut index = limit.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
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

/// Split raw text into chunks whose escaped form fits `limit` bytes, preferring
/// a line break when there is one.
pub(crate) fn split_escaped(text: &str, limit: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut escaped_len = 0;
        let mut end = start;
        let mut last_newline = None;
        for (index, ch) in text[start..].char_indices() {
            let escaped = escape_html(&ch.to_string()).len();
            if escaped_len + escaped > limit && index > 0 {
                break;
            }
            if ch == '\n' {
                last_newline = Some(start + index + ch.len_utf8());
            }
            escaped_len += escaped;
            end = start + index + ch.len_utf8();
        }
        if end < text.len()
            && let Some(newline) = last_newline
        {
            end = newline;
        }
        chunks.push(text[start..end].to_string());
        start = end;
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, summary: Option<&str>) -> ToolCall {
        ToolCall::new("c1".into(), name.into(), summary.map(str::to_string))
    }

    #[test]
    fn test_running_call_shows_the_full_command() {
        let message = tool_message(
            &call("bash", Some("grep -in tgpi /var/log/messages")),
            Some("grep -in tgpi /var/log/messages"),
            &[],
            ToolVerbosity::Summary,
        );
        assert_eq!(
            message,
            "🔧 <b>bash</b>\n<pre>grep -in tgpi /var/log/messages</pre>"
        );
    }

    #[test]
    fn test_finished_call_shows_the_duration() {
        let mut call = call("read", Some("src/main.rs"));
        call.is_error = Some(false);
        call.duration_ms = Some(1_240);
        assert_eq!(
            tool_message(&call, Some("src/main.rs"), &[], ToolVerbosity::Summary),
            "✅ <b>read</b> · 1.2s\n<pre>src/main.rs</pre>"
        );
    }

    #[test]
    fn test_none_hides_every_call() {
        assert!(!is_visible(
            ToolVerbosity::None,
            &call("bash", Some("ls"))
        ));
    }

    #[test]
    fn test_errors_only_hides_a_healthy_call() {
        let mut call = call("bash", Some("ls"));
        call.is_error = Some(false);
        assert!(!is_visible(ToolVerbosity::ErrorsOnly, &call));
        call.is_error = Some(true);
        assert!(is_visible(ToolVerbosity::ErrorsOnly, &call));
    }

    #[test]
    fn test_a_failure_shows_its_output_tail() {
        let mut call = call("bash", Some("false"));
        call.is_error = Some(true);
        let tail = vec!["exit status 1".to_string()];
        assert_eq!(
            tool_message(&call, Some("false"), &tail, ToolVerbosity::Summary),
            "❌ <b>bash</b>\n<pre>false</pre>\n<pre>exit status 1</pre>"
        );
    }

    #[test]
    fn test_output_tail_belongs_to_all() {
        let call = call("bash", Some("make"));
        let tail = vec!["line".to_string()];
        assert!(!tool_message(&call, Some("make"), &tail, ToolVerbosity::Summary).contains("<pre>line"));
        assert!(
            tool_message(&call, Some("make"), &tail, ToolVerbosity::All).contains("<pre>line</pre>")
        );
    }

    #[test]
    fn test_command_is_escaped_and_kept_whole() {
        let long = "a".repeat(400);
        let message = tool_message(
            &call("bash", Some(&long)),
            Some(&long),
            &[],
            ToolVerbosity::Summary,
        );
        assert!(message.contains(&long));
        assert!(
            tool_message(
                &call("bash", Some("a < b && c")),
                Some("a < b && c"),
                &[],
                ToolVerbosity::Summary
            )
            .contains("a &lt; b &amp;&amp; c")
        );
    }

    #[test]
    fn test_a_long_command_is_split_into_valid_messages() {
        let command = (0..300)
            .map(|index| format!("echo line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = command_chunks(Some(&command));
        assert!(chunks.len() > 1);
        assert_eq!(chunks.concat(), command);
        for chunk in &chunks {
            let message = command_message(chunk);
            assert!(message.len() <= TELEGRAM_MESSAGE_LIMIT);
        }
    }

    #[test]
    fn test_reasoning_is_a_folded_blockquote() {
        let messages = thinking_messages("  weigh the options\nand choose  ");
        assert_eq!(
            messages,
            vec!["<blockquote expandable>weigh the options\nand choose</blockquote>"]
        );
        assert!(thinking_messages("  ").is_empty());
    }

    #[test]
    fn test_answer_body_formats_without_a_placeholder() {
        assert_eq!(answer_body(""), "");
        assert_eq!(answer_body("  "), "");
        assert_eq!(answer_body("hi"), "hi");
        assert_eq!(answer_body("**hi**"), "<b>hi</b>");
    }

    #[test]
    fn test_chunk_waits_for_a_paragraph() {
        let mut buffer = "short text".to_string();
        assert!(take_text_chunk(&mut buffer).is_none());
        assert_eq!(buffer, "short text");

        let mut buffer = format!("{}

rest", "a".repeat(TEXT_CHUNK_MIN));
        assert_eq!(
            take_text_chunk(&mut buffer),
            Some(format!("{}

", "a".repeat(TEXT_CHUNK_MIN)))
        );
        assert_eq!(buffer, "rest");
    }

    #[test]
    fn test_chunk_cuts_a_long_paragraph_at_a_line() {
        let mut buffer = format!("{}
{}", "a".repeat(3000), "b".repeat(1000));
        let chunk = take_text_chunk(&mut buffer).expect("a chunk");
        assert_eq!(chunk.len(), 3001, "cut after the line break");
        assert!(chunk.ends_with('\n'));
        assert_eq!(buffer, "b".repeat(1000));
    }

    #[test]
    fn test_chunk_never_splits_a_character() {
        // 4000 bytes of a two-byte character with no break: the cut lands on a
        // character boundary, and every character survives.
        let text = "\u{044f}".repeat(2000);
        let mut buffer = text.clone();
        let chunk = take_text_chunk(&mut buffer).expect("a chunk");
        assert!(chunk.len() <= TEXT_CHUNK_MAX);
        assert_eq!(chunk.chars().count() * 2, chunk.len());
        assert_eq!(format!("{chunk}{}", buffer), text);
    }

    #[test]
    fn test_chunk_ignores_a_break_too_close_to_the_start() {
        let mut buffer = format!("x\n\n{}", "y".repeat(400));
        // The only paragraph break is at the start, so the text waits.
        assert!(take_text_chunk(&mut buffer).is_none());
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
