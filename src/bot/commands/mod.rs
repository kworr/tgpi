pub mod context;
pub mod model;
pub mod sessions;
pub mod status;
pub mod tree;

use tgbot::api::Client;
use tgbot::types::{BotCommand, Message, SetBotCommands};

use crate::bot::handler::HandlerState;
use crate::bot::tg;
use crate::bot::transport;

/// All TelePi bot commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Welcome & session info
    Start,
    Help,
    New,
    Sessions,
    Handback,
    Abort,
    Retry,
    Model,
    Tree,
    Context,
    Status,
}

impl Command {
    /// Every command with the description shown in Telegram's command menu.
    pub fn all() -> &'static [(Command, &'static str, &'static str)] {
        &[
            (Command::Start, "start", "Welcome & session info"),
            (Command::Help, "help", "Show usage guide"),
            (Command::New, "new", "Create a new session"),
            (Command::Sessions, "sessions", "List and switch sessions"),
            (Command::Handback, "handback", "Resume session in terminal"),
            (Command::Abort, "abort", "Cancel running operation"),
            (Command::Retry, "retry", "Re-send last prompt"),
            (Command::Model, "model", "Switch AI model"),
            (Command::Tree, "tree", "View conversation tree"),
            (Command::Context, "context", "Show context window usage"),
            (
                Command::Status,
                "status",
                "Post or refresh the pinned status message",
            ),
        ]
    }

    /// Parse `/command` (with optional `@botname` and arguments).
    pub fn parse(text: &str) -> Option<Command> {
        let name = text.split_whitespace().next()?.trim_start_matches('/');
        let name = name.split('@').next()?.to_ascii_lowercase();
        Command::all()
            .iter()
            .find(|(_, n, _)| *n == name)
            .map(|(cmd, _, _)| *cmd)
    }
}

/// Register bot commands with Telegram for the command menu.
pub async fn register_menu(bot: &Client) -> crate::error::Result<()> {
    let commands: Vec<BotCommand> = Command::all()
        .iter()
        .map(|(_, name, description)| BotCommand::new(*name, *description))
        .collect::<Result<_, _>>()
        .map_err(|e| crate::error::TelePiError::Telegram(format!("bad bot command: {e}")))?;
    bot.execute(SetBotCommands::new(commands)).await?;
    Ok(())
}

/// Dispatch a command to the appropriate handler.
pub async fn dispatch(
    bot: &Client,
    msg: &Message,
    cmd: Command,
    state: &HandlerState,
) -> crate::error::Result<()> {
    match cmd {
        Command::Start | Command::Help => {
            let user = tg::user_id(msg).unwrap_or(0) as u64;
            if !state.config.is_allowed_user(user) {
                transport::send_in_html(
                    bot,
                    tg::chat_id(msg),
                    tg::thread_id(msg),
                    "⛔ You are not authorized.",
                )
                .await?;
                return Ok(());
            }
            send_welcome(bot, msg, state).await?;
        }
        Command::New => sessions::cmd_new(bot, msg, state).await?,
        Command::Sessions => sessions::cmd_sessions(bot, msg, state).await?,
        Command::Handback => sessions::cmd_handback(bot, msg, state).await?,
        Command::Abort => {
            crate::bot::handler::abort_handler(bot, msg, state).await?;
        }
        Command::Retry => {
            crate::bot::handler::retry_handler(bot, msg, state).await?;
        }
        Command::Model => model::cmd_model(bot, msg, state).await?,
        Command::Tree => tree::cmd_tree(bot, msg, state).await?,
        Command::Context => context::cmd_context(bot, msg, state).await?,
        Command::Status => status::cmd_status(bot, msg, state).await?,
    }
    Ok(())
}

/// Send the welcome / help message with current session info.
async fn send_welcome(
    bot: &Client,
    msg: &Message,
    state: &HandlerState,
) -> crate::error::Result<()> {
    let mut text = String::from(
        "👋 <b>Welcome to TelePi</b>\n\n\
         Telegram bridge for the Pi coding agent.\n\n",
    );

    // Show current session info if exists
    let ctx = crate::bot::state::chat_key_to_context(&crate::bot::state::chat_key(
        tg::chat_id(msg),
        tg::thread_id(msg),
    ));
    if let Ok(session) = state.sessions.get_or_create(&ctx).await {
        let info = session.info();
        text.push_str(&format!(
            "📌 <b>Current session:</b> <code>{}</code>\n\n",
            info.session_id
        ));
    }

    text.push_str(
        "<b>Commands:</b>\n\
         /new — Create a new session\n\
         /sessions — List and switch sessions\n\
         /handback — Resume session in terminal\n\
         /model — Switch AI model\n\
         /tree — View conversation tree\n\
         /context — Show context window usage\n\
         /status — Post or refresh the pinned status message\n\
         /retry — Re-send last prompt\n\
         /abort — Cancel running operation\n\
         /help — Show this message\n\n\
         Send me a text message, voice note, or photo to interact with Pi.",
    );

    transport::send_in_html(bot, tg::chat_id(msg), tg::thread_id(msg), text).await?;

    Ok(())
}
