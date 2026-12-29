use log::warn;
use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::tg;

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

    let text = tree_message(&rendered);

    state.outbox.send_text(
        bot,
        tg::chat_id(msg),
        state.thread_id(msg),
        Some(msg.id),
        text,
    );

    Ok(())
}

fn tree_message(rendered: &str) -> String {
    match crate::format::preformatted(rendered) {
        Ok(pre) => format!("🌳 <b>Session Tree</b>\n\n{pre}"),
        Err(error) => {
            warn!("cannot format session tree: error={error}");
            "❌ Session tree cannot be displayed.".to_string()
        }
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
    fn tree_message_falls_back_when_preformatted_rejects_entries() {
        assert_eq!(
            tree_message("x</pre><pre>y"),
            "❌ Session tree cannot be displayed."
        );
        assert!(tree_message("plain entry").contains("Session Tree"));
    }
}
