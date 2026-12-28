use log::warn;
use stacked_errors::StackableErr;
use tgbot::api::Client;
use tgbot::types::Message;

use crate::bot::tg;

use crate::bot::handler::HandlerState;
use crate::bot::transport;
use crate::pi::tree;

/// /tree — View the conversation tree
pub async fn cmd_tree(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let key = crate::bot::state::chat_key(tg::chat_id(msg), tg::thread_id(msg));
    let ctx = crate::bot::state::chat_key_to_context(&key);

    let session = match state.sessions.get_or_create(&ctx).await {
        Ok(s) => s,
        Err(e) => {
            transport::send_in(
                bot,
                tg::chat_id(msg),
                tg::thread_id(msg),
                format!("❌ Session error: {e}"),
            )
            .await
            .stack()?;
            return Ok(());
        }
    };

    let info = session.info();
    let workspace = &info.workspace;

    // Find session directories for this workspace
    let session_dirs = tree::find_session_dirs(workspace);

    if session_dirs.is_empty() {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "🌳 No sessions found for this workspace.",
        )
        .await
        .stack()?;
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
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "🌳 No session data found.",
        )
        .await
        .stack()?;
        return Ok(());
    }

    let tree_nodes = tree::build_tree(all_entries);
    let rendered = tree::render_tree(&tree_nodes, 4, 30);

    let text = format!(
        "🌳 <b>Session Tree</b>\n\n{}",
        crate::format::preformatted(&rendered)?
    );

    transport::send_text(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg),
        Some(msg.id),
        &text,
    )
    .await
    .stack()?;

    Ok(())
}

/// /branch — Navigate to a tree entry
pub async fn cmd_branch(
    bot: &Client,
    msg: &Message,
    _state: &HandlerState,
) -> crate::error::Result<()> {
    // Parse the entry ID from the command arguments
    let args: Vec<&str> = tg::text(msg)
        .map(|t| t.split_whitespace().skip(1).collect())
        .unwrap_or_default();

    if args.is_empty() {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "🌿 Usage: /branch <entry-id>\n\nUse /tree to see available entries.",
        )
        .await
        .stack()?;
        return Ok(());
    }

    let _entry_id = args[0];

    // TODO: Implement actual branch navigation
    // This would involve setting the Pi session's current position
    transport::send_in(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg),
        "🌿 Branch navigation — coming soon.",
    )
    .await
    .stack()?;

    Ok(())
}

/// /label — Label a tree entry
pub async fn cmd_label(
    bot: &Client,
    msg: &Message,
    _state: &HandlerState,
) -> crate::error::Result<()> {
    let args: Vec<&str> = tg::text(msg)
        .map(|t| t.split_whitespace().skip(1).collect())
        .unwrap_or_default();

    if args.is_empty() {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "🏷️ Usage: /label <entry-id> <name>\n\nUse /tree to see available entries.",
        )
        .await
        .stack()?;
        return Ok(());
    }

    if args.len() < 2 {
        transport::send_in(
            bot,
            tg::chat_id(msg),
            tg::thread_id(msg),
            "🏷️ Usage: /label <entry-id> <name>",
        )
        .await
        .stack()?;
        return Ok(());
    }

    let _entry_id = args[0];
    let _label = args[1..].join(" ");

    // TODO: Implement actual labeling (store in state)
    transport::send_in(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg),
        "🏷️ Tree labeling — coming soon.",
    )
    .await
    .stack()?;

    Ok(())
}
