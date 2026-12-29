use log::warn;
use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::tg;
use crate::bot::transport::TELEGRAM_MESSAGE_LIMIT;

use crate::bot::handler::HandlerState;
use crate::pi::tree;

/// /tree — View the conversation tree
pub async fn cmd_tree(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), state.thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            state.outbox.send_in(
                bot,
                tg::chat_id(msg),
                state.thread_id(msg),
                format!("❌ Session error: {e}"),
            );
            return Ok(());
        }
    };

    let info = session.info();
    let workspace = &info.workspace;

    // Find session directories for this workspace
    let session_dirs = tree::find_session_dirs(workspace);

    if session_dirs.is_empty() {
        state.outbox.send_in(
            bot,
            tg::chat_id(msg),
            state.thread_id(msg),
            "🌳 No sessions found for this workspace.",
        );
        return Ok(());
    }

    // Find the latest session file
    let mut all_entries = Vec::new();
    for dir in &session_dirs {
        if let Some(jsonl_path) = tree::find_latest_session_file(dir) {
            match tree::parse_session_jsonl(&jsonl_path) {
                Ok(entries) => all_entries.extend(entries),
                Err(error) => {
                    warn!(
                        "cannot parse session tree file: path={} error={error}",
                        jsonl_path.display()
                    );
                }
            }
        }
    }

    if all_entries.is_empty() {
        state.outbox.send_in(
            bot,
            tg::chat_id(msg),
            state.thread_id(msg),
            "🌳 No session data found.",
        );
        return Ok(());
    }

    let tree_nodes = tree::build_tree(all_entries);
    let rendered = tree::render_tree(&tree_nodes, 4, 30);

    let chat_id = tg::chat_id(msg);
    let thread = state.thread_id(msg);
    for (index, text) in tree_messages(&rendered).into_iter().enumerate() {
        let reply_to = (index == 0).then_some(msg.id);
        state.outbox.send_text(bot, chat_id, thread, reply_to, text);
    }

    Ok(())
}

const TREE_HEADER: &str = "🌳 <b>Session Tree</b>\n\n";
const TREE_FALLBACK: &str = "❌ Session tree cannot be displayed.";
const PRE_WRAPPER_LEN: usize = "<pre></pre>".len();

fn tree_messages(rendered: &str) -> Vec<String> {
    match build_tree_messages(rendered) {
        Ok(messages) => messages,
        Err(error) => {
            warn!("cannot format session tree: error={error}");
            vec![TREE_FALLBACK.to_string()]
        }
    }
}

fn build_tree_messages(rendered: &str) -> crate::error::Result<Vec<String>> {
    crate::format::validate(rendered)?;
    let budget = TELEGRAM_MESSAGE_LIMIT.saturating_sub(TREE_HEADER.len() + PRE_WRAPPER_LEN);
    let mut messages = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for line in rendered.split_inclusive('\n') {
        for piece in split_line_by_escaped_len(line, budget) {
            let piece_len = escaped_len(piece);
            if !current.is_empty() && current_len + piece_len > budget {
                push_tree_message(&mut messages, &mut current, &mut current_len)?;
            }
            current.push_str(piece);
            current_len += piece_len;
        }
    }

    if !current.is_empty() {
        push_tree_message(&mut messages, &mut current, &mut current_len)?;
    }
    if messages.is_empty() {
        let pre = crate::format::preformatted("")?;
        messages.push(format!("{TREE_HEADER}{pre}"));
    }
    Ok(messages)
}

fn push_tree_message(
    messages: &mut Vec<String>,
    current: &mut String,
    current_len: &mut usize,
) -> crate::error::Result<()> {
    let pre = crate::format::preformatted(current)?;
    let message = if messages.is_empty() {
        format!("{TREE_HEADER}{pre}")
    } else {
        pre
    };
    messages.push(message);
    current.clear();
    *current_len = 0;
    Ok(())
}

fn split_line_by_escaped_len(line: &str, max_len: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut escaped = 0usize;
    for (index, ch) in line.char_indices() {
        let ch_len = escaped_char_len(ch);
        if escaped + ch_len > max_len && index > start {
            pieces.push(&line[start..index]);
            start = index;
            escaped = 0;
        }
        escaped += ch_len;
    }
    pieces.push(&line[start..]);
    pieces
}

fn escaped_len(text: &str) -> usize {
    text.chars().map(escaped_char_len).sum()
}

fn escaped_char_len(ch: char) -> usize {
    match ch {
        '&' => 5,
        '<' | '>' => 4,
        _ => ch.len_utf8(),
    }
}

/// /branch — Navigate to a tree entry
pub async fn cmd_branch(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    // Parse the entry ID from the command arguments
    let args: Vec<&str> = tg::text(msg)
        .map(|t| t.split_whitespace().skip(1).collect())
        .unwrap_or_default();

    if args.is_empty() {
        state.outbox.send_in(
            bot,
            tg::chat_id(msg),
            state.thread_id(msg),
            "🌿 Usage: /branch <entry-id>\n\nUse /tree to see available entries.",
        );
        return Ok(());
    }

    let _entry_id = args[0];

    // TODO: Implement actual branch navigation
    // This would involve setting the Pi session's current position
    state.outbox.send_in(
        bot,
        tg::chat_id(msg),
        state.thread_id(msg),
        "🌿 Branch navigation — coming soon.",
    );

    Ok(())
}

/// /label — Label a tree entry
pub async fn cmd_label(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let args: Vec<&str> = tg::text(msg)
        .map(|t| t.split_whitespace().skip(1).collect())
        .unwrap_or_default();

    if args.is_empty() {
        state.outbox.send_in(
            bot,
            tg::chat_id(msg),
            state.thread_id(msg),
            "🏷️ Usage: /label <entry-id> <name>\n\nUse /tree to see available entries.",
        );
        return Ok(());
    }

    if args.len() < 2 {
        state.outbox.send_in(
            bot,
            tg::chat_id(msg),
            state.thread_id(msg),
            "🏷️ Usage: /label <entry-id> <name>",
        );
        return Ok(());
    }

    let _entry_id = args[0];
    let _label = args[1..].join(" ");

    // TODO: Implement actual labeling (store in state)
    state.outbox.send_in(
        bot,
        tg::chat_id(msg),
        state.thread_id(msg),
        "🏷️ Tree labeling — coming soon.",
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_messages_fall_back_when_preformatted_rejects_entries() {
        assert_eq!(
            tree_messages("x</pre><pre>y"),
            vec![TREE_FALLBACK.to_string()]
        );
        let messages = tree_messages("plain entry");
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("Session Tree"));
    }

    #[test]
    fn tree_messages_split_large_trees_into_valid_html_messages() {
        for preview in ["<".repeat(60), "😀".repeat(60)] {
            let rendered = (0..30)
                .map(|index| format!("├── 👤 {preview} [entry-{index:02}]\n"))
                .collect::<String>();
            let messages = tree_messages(&rendered);

            assert!(messages.len() > 1, "preview={preview}");
            for message in &messages {
                assert!(
                    message.len() <= TELEGRAM_MESSAGE_LIMIT,
                    "message is {} bytes",
                    message.len()
                );
                assert_eq!(message.matches("<pre>").count(), 1);
                assert_eq!(message.matches("</pre>").count(), 1);
            }
            assert!(messages[0].starts_with("🌳 <b>Session Tree</b>\n\n<pre>"));
            for message in &messages[1..] {
                assert!(message.starts_with("<pre>"));
                assert!(!message.contains("Session Tree"));
            }
            if preview == "<".repeat(60) {
                let escaped: usize = messages
                    .iter()
                    .map(|message| message.matches("&lt;").count())
                    .sum();
                assert_eq!(escaped, 30 * 60);
            }
        }
    }

    #[test]
    fn tree_messages_split_an_oversized_line_without_breaking_wrappers() {
        let rendered = "x".repeat(TELEGRAM_MESSAGE_LIMIT * 2);
        let messages = tree_messages(&rendered);

        assert!(messages.len() >= 2);
        for message in &messages {
            assert!(message.len() <= TELEGRAM_MESSAGE_LIMIT);
            assert_eq!(message.matches("<pre>").count(), 1);
            assert_eq!(message.matches("</pre>").count(), 1);
        }
    }
}
