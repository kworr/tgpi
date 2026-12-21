use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tgbot::types::Message;

use crate::bot::handler::HandlerState;
use crate::bot::picker::{ModelPicker, PickerCache};
use crate::bot::router::Router;
use crate::bot::state::BotChatState;
use crate::bot::tool_state::ToolStateStore;
use crate::config::TgpiConfig;
use crate::pi::registry::SessionRegistry;
use crate::store::ChatStore;

use super::*;

fn message() -> Message {
    serde_json::from_str(
        r#"{"message_id":1,"date":1700000000,"chat":{"id":10,"type":"supergroup","title":"T"},"message_thread_id":20,"from":{"id":5,"is_bot":false,"first_name":"A"},"text":"hello"}"#,
    )
    .expect("valid message")
}

fn other_message() -> Message {
    serde_json::from_str(
        r#"{"message_id":2,"date":1700000000,"chat":{"id":10,"type":"supergroup","title":"T"},"message_thread_id":20,"from":{"id":5,"is_bot":false,"first_name":"A"},"location":{"latitude":1.0,"longitude":2.0}}"#,
    )
    .expect("valid location message")
}

fn command(command: Command) -> BotUpdate {
    BotUpdate::Command {
        message: message(),
        command,
    }
}

fn handler_state(dir: &std::path::Path) -> HandlerState {
    let config = Arc::new(TgpiConfig {
        telegram_bot_token: "test".to_string(),
        telegram_allowed_user_ids: vec![5],
        workspace: dir.to_path_buf(),
        proxy: None,
        log_level: String::new(),
        tool_verbosity: Default::default(),
        openai_api_key: None,
        sherpa_onnx_model_dir: None,
        sherpa_onnx_num_threads: 1,
        pi_session_path: None,
        pi_model: None,
        pi_timeout_secs: 1,
        status_enabled: false,
        status_update_every: 0,
        status_pin: false,
        config_source: crate::config::ConfigSource::Missing,
    });
    let store = Arc::new(ChatStore::load(dir.join("state.toml")));
    HandlerState {
        sessions: SessionRegistry::new(config.clone(), store.clone()),
        chat_state: BotChatState::new(),
        http: reqwest::Client::new(),
        picker_cache: PickerCache::default(),
        tool_state: ToolStateStore::default(),
        store,
        bot_username: None,
        config,
    }
}

#[test]
fn handler_state_clones_share_picker_and_search_state() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = handler_state(dir.path());
    let replacement = state.clone();

    smol::block_on(async {
        state
            .picker_cache
            .insert(10, 99, Some(20), ModelPicker::default())
            .await;
        state.picker_cache.retire(10, 99, Some(20)).await;
        let key = "10::20".to_string();
        state.chat_state.begin_search_reply(&key).await;

        assert!(
            replacement
                .picker_cache
                .get(10, 99)
                .await
                .is_some_and(|picker| picker.retired)
        );
        assert!(replacement.chat_state.has_search_reply(&key).await);
    });
}

#[test]
fn actor_loop_processes_a_routed_update() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let state = handler_state(dir.path());
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: Some(20),
    };
    let chat_key = chat_key(&key).expect("chat key");
    let bot = tgbot::api::Client::new("test").expect("Telegram client");
    let actor_state = state.clone();
    let actor_bot = bot.clone();
    let router: Router<BotUpdate> = Router::spawn(
        move |ctx, rx| {
            let state = actor_state.clone();
            let bot = actor_bot.clone();
            async move { run(ctx, rx, bot, state).await }
        },
        Duration::from_millis(5),
    );

    smol::block_on(async {
        state
            .chat_state
            .begin_search_reply(&chat_key)
            .await;
        router
            .handle()
            .update(key, BotUpdate::Other(other_message()))
            .await
            .expect("route location update");
        let deadline = Instant::now() + Duration::from_millis(500);
        while state.chat_state.has_search_reply(&chat_key).await
            && Instant::now() < deadline
        {
            smol::Timer::after(Duration::from_millis(1)).await;
        }
        assert!(
            !state.chat_state.has_search_reply(&chat_key).await,
            "actor did not cancel the search wait"
        );
        router.shutdown().await;
    });
}

#[test]
fn text_steers_only_during_an_active_rpc_prompt() {
    let text = BotUpdate::Text(message());
    assert_eq!(
        running_action(&text, WorkKind::Prompt, true, false, true),
        RunningAction::Steer
    );
    assert_eq!(
        running_action(&text, WorkKind::Prompt, true, false, false),
        RunningAction::Queue
    );
    assert_eq!(
        running_action(&text, WorkKind::Prompt, true, true, true),
        RunningAction::Queue
    );
    assert_eq!(
        running_action(&text, WorkKind::Command, true, false, true),
        RunningAction::Queue
    );
}

#[test]
fn unsupported_media_is_actor_serialized_for_search_cancellation() {
    assert_eq!(
        work_kind(&BotUpdate::Other(message())),
        WorkKind::Command
    );
}

#[test]
fn dropped_work_report_includes_generation_and_sequence_range() {
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: Some(20),
    };
    let pending = VecDeque::from([
        ActorUpdate {
            seq: 3,
            payload: BotUpdate::Text(message()),
        },
        ActorUpdate {
            seq: 4,
            payload: BotUpdate::Text(message()),
        },
    ]);

    let reason = dropped_reason(&key, 7, Some(2), &pending).expect("dropped work");
    assert!(reason.contains("generation=7"), "{reason}");
    assert!(reason.contains("running_seq=Some(2)"), "{reason}");
    assert!(reason.contains("pending_range=3..4"), "{reason}");
    assert!(reason.contains("pending_count=2"), "{reason}");
    assert!(dropped_reason(&key, 7, None, &VecDeque::new()).is_none());
}

#[test]
fn telegram_session_context_preserves_the_full_key() {
    let key = ConversationKey::Telegram {
        chat_id: 10,
        message_thread_id: Some(20),
    };
    assert_eq!(
        session_context(&key),
        Some(SessionContext {
            chat_id: 10,
            message_thread_id: Some(20),
        })
    );
    assert_eq!(chat_key(&key).as_deref(), Some("10::20"));
}

#[test]
fn failed_abort_preserves_running_work() {
    let mut running = Some(RunningWork {
        future: Box::pin(async {}),
        kind: WorkKind::Prompt,
        seq: 1,
    });
    let failure = Err(TgpiError::PiProcess("abort failed".to_string()));
    assert!(!finish_abort(&failure, &mut running));
    assert!(running.is_some());

    let confirmed = Ok(());
    assert!(finish_abort(&confirmed, &mut running));
    assert!(running.is_none());
}

#[test]
fn immediate_controls_do_not_reorder_ordinary_work() {
    let text = BotUpdate::Text(message());
    assert_eq!(
        running_action(&text, WorkKind::Prompt, false, false, true),
        RunningAction::Queue
    );
    assert_eq!(
        running_action(&command(Command::Abort), WorkKind::Prompt, false, false, true),
        RunningAction::Abort
    );
    assert_eq!(
        running_action(&command(Command::New), WorkKind::Prompt, false, false, true),
        RunningAction::BusyNew
    );
    assert_eq!(
        running_action(&command(Command::Retry), WorkKind::Prompt, false, false, true),
        RunningAction::BusyRetry
    );
}
