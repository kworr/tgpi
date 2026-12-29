use stacked_errors::StackableErr;
pub mod context;
pub mod model;
pub mod sessions;
pub mod tree;

use std::sync::Arc;

use tgbot::api::Client;
use tgbot::types::{
    BotCommand, KeyboardButton, Message, ReplyKeyboardMarkup, ReplyMarkup, SetBotCommands,
    TextEntity,
};

use crate::bot::handler::HandlerState;
use crate::bot::outbox::Outbox;
use crate::bot::tg;
use crate::pi::session::PromptGate;

/// All tgpi bot commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// General command keyboard
    Start,
    Help,
    New,
    Clear,
    Sessions,
    Handback,
    Abort,
    Retry,
    Model,
    Tree,
    Context,
}

impl Command {
    /// Every command with the description shown in Telegram's command menu.
    pub fn all() -> &'static [(Command, &'static str, &'static str)] {
        &[
            (Command::Start, "start", "Show command keyboard"),
            (Command::Help, "help", "Show usage guide"),
            (
                Command::New,
                "new",
                "Create a new topic with a fresh session",
            ),
            (Command::Clear, "clear", "Reset this topic's session"),
            (Command::Sessions, "sessions", "List and switch sessions"),
            (Command::Handback, "handback", "Resume session in terminal"),
            (Command::Abort, "abort", "Cancel running operation"),
            (Command::Retry, "retry", "Re-send last prompt"),
            (Command::Model, "model", "Switch AI model"),
            (Command::Tree, "tree", "View conversation tree"),
            (Command::Context, "context", "Show context window usage"),
        ]
    }

    /// Parse a `/command` from a message, using Telegram's `bot_command` entity.
    ///
    /// The entity is what makes the text a command: only an entity at offset
    /// zero is accepted, so an ordinary prompt such as `Explain /new ...` never
    /// parses as [`Command::New`]. `me` is this bot's own username from
    /// `getMe`; it is compared with an explicit `@recipient`, so a command
    /// addressed to another bot in a shared chat stays a prompt for us.
    pub fn parse(msg: &Message, me: Option<&str>) -> Option<Command> {
        let text = msg.get_text()?;
        let commands = text.get_bot_commands()?.into_iter();
        let positions = text.entities.as_ref()?.into_iter().filter_map(|entity| {
            if let TextEntity::BotCommand(position) = entity {
                Some(position)
            } else {
                None
            }
        });
        // `get_bot_commands` drops entity positions. Pair the two iterators,
        // which visit the same entities in the same order, and keep only offset zero.
        let command = positions
            .zip(commands)
            .find_map(|(position, command)| (position.offset == 0).then_some(command))?;
        // An unknown own username keeps the permissive behaviour: a failed
        // `getMe` must not lock every command out.
        let addressed_to_us = match (&command.bot_name, me) {
            (Some(recipient), Some(me)) => me.eq_ignore_ascii_case(recipient),
            _ => true,
        };
        if !addressed_to_us {
            return None;
        }
        let name = command.command.strip_prefix('/')?.to_ascii_lowercase();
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
        .map(|(_, name, description)| BotCommand::new(*name, *description).stack())
        .collect::<crate::error::Result<Vec<_>>>()
        .stack_err("bad bot command")?;
    bot.execute(SetBotCommands::new(commands)).await.stack()?;
    Ok(())
}

/// Dispatch a command to the appropriate handler.
pub async fn dispatch(
    bot: &Client,
    msg: &Message,
    cmd: Command,
    state: &HandlerState,
    prompt_gate: Arc<PromptGate>,
) -> crate::error::Result<()> {
    match cmd {
        Command::Start => {}
        Command::Help => send_help(&state.outbox, bot, msg, state.private_topics_enabled).await?,
        Command::New => {
            state.outbox.send_error(
                bot,
                tg::chat_id(msg),
                state.thread_id(msg),
                "❌ /new topic creation is unavailable in this path.",
            );
        }
        Command::Clear => sessions::cmd_clear(bot, msg, state).await?,
        Command::Sessions => sessions::cmd_sessions(bot, msg, state).await?,
        Command::Handback => sessions::cmd_handback(bot, msg, state).await?,
        Command::Abort => {
            crate::bot::handler::abort_handler(state, bot, msg).await?;
        }
        Command::Retry => {
            crate::bot::handler::retry_handler(bot, msg, state, prompt_gate).await?;
        }
        Command::Model => model::cmd_model(bot, msg, state).await?,
        Command::Tree => tree::cmd_tree(bot, msg, state).await?,
        Command::Context => context::cmd_context(bot, msg, state).await?,
    }
    Ok(())
}

/// Show the General control keyboard without creating a session.
pub async fn send_general_start(
    outbox: &Outbox,
    bot: &Client,
    msg: &Message,
    private_topics_enabled: bool,
) -> crate::error::Result<()> {
    outbox.send_in_with_markup(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg, private_topics_enabled),
        "👋 <b>Welcome to tgpi</b>\n\nChoose a command:",
        general_keyboard(),
    );
    Ok(())
}

/// Render the same static help in General and forum topics.
pub async fn send_help(
    outbox: &Outbox,
    bot: &Client,
    msg: &Message,
    private_topics_enabled: bool,
) -> crate::error::Result<()> {
    outbox.send_in_html(
        bot,
        tg::chat_id(msg),
        tg::thread_id(msg, private_topics_enabled),
        help_text(),
    );
    Ok(())
}

fn general_keyboard() -> ReplyMarkup {
    ReplyKeyboardMarkup::from(vec![vec![
        KeyboardButton::new("/new"),
        KeyboardButton::new("/model"),
        KeyboardButton::new("/help"),
    ]])
    .with_resize_keyboard(true)
    .with_is_persistent(true)
    .into()
}

fn help_text() -> &'static str {
    "<b>General:</b>\n\
     /new — Create a new topic with a fresh session\n\
     /model — Set the global default model\n\
     /help — Show this help\n\n\
     <b>Forum topics:</b>\n\
     /new — Create another topic with a fresh session\n\
     /clear — Reset this topic's session\n\
     /model — Switch this session's model\n\
     /retry — Re-send the last prompt\n\
     /abort — Cancel the running operation\n\
     /context — Show context window usage\n\
     /tree — View the conversation tree\n\
     /handback — Resume this session in the terminal\n\n\
     Send text, voice, or photo only in a forum topic."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_keyboard_is_persistent_and_help_has_no_session_lookup() {
        let markup = serde_json::to_value(general_keyboard()).expect("serialize keyboard");
        assert_eq!(markup["is_persistent"], true);
        assert_eq!(markup["resize_keyboard"], true);
        assert_eq!(markup["keyboard"][0][0]["text"], "/new");
        assert_eq!(markup["keyboard"][0][1]["text"], "/model");
        assert_eq!(markup["keyboard"][0][2]["text"], "/help");
        assert!(markup["keyboard"][1].is_null());

        let help = help_text();
        assert!(!help.contains("Current session"));
        assert!(help.contains("/clear"));
        assert!(help.contains("Create a new topic"));
        assert!(help.contains("global default model"));
        assert!(help.contains("General"));
    }
}
