#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::*;
use crate::pi::process as process_utils;
use crate::pi::process::{pid_exists, pid_exited, wait_for_pid};

fn test_session(dir: &Path) -> CliSession {
    CliSession {
        config: Arc::new(TgpiConfig {
            telegram_bot_token: String::new(),
            telegram_allowed_user_ids: Vec::new(),
            workspace: dir.to_path_buf(),
            proxy: None,
            log_level: String::new(),
            tool_verbosity: Default::default(),
            openai_api_key: None,
            sherpa_onnx_model_dir: None,
            sherpa_onnx_num_threads: 1,
            pi_session_path: None,
            pi_timeout_secs: 1,
            pi_compact_threshold_tokens: 0,
            status_enabled: false,
            status_update_every: 0,
            status_pin: false,
            session_retention_days: 365,
            config_source: crate::config::ConfigSource::Missing,
        }),
        ctx: SessionContext {
            chat_id: 1,
            message_thread_id: 20,
        },
        session_path: dir.join("session.jsonl"),
        workspace: dir.to_path_buf(),
        session_id: "process-test".to_string(),
        model: Mutex::new(None),
        running_child: Arc::new(Mutex::new(None)),
    }
}

async fn spawn_sleep(session: &CliSession) -> u32 {
    let child = process_utils::command(Path::new("sleep"))
        .arg("30")
        .spawn()
        .expect("spawn own child");
    let pid = child.id();
    *session.running_child.lock().await = Some(child);
    pid
}

async fn cleanup_child(session: &CliSession) {
    // Always clean up the test child, including when an assertion fails. A handle that
    // already exited or was reaped must not be signalled again: its process group ID
    // may have been reused.
    let mut running_child = session.running_child.lock().await;
    if let Some(child) = running_child.as_mut() {
        if matches!(child.try_status(), Ok(None)) {
            process_utils::kill(child).ok();
        }
        child.status().await.ok();
    }
    *running_child = None;
}

fn fake_pi(dir: &Path) -> PathBuf {
    let path = dir.join("fake-pi.sh");
    std::fs::write(
        &path,
        "#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$!\" > descendant.pid\nwait\n",
    )
    .expect("write fake pi");
    let mut permissions = std::fs::metadata(&path)
        .expect("fake pi metadata")
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(&path, permissions).expect("make fake pi executable");
    path
}

#[test]
fn turn_timeout_kills_and_reaps_own_child() {
    smol::block_on(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session = test_session(dir.path());
        let program = fake_pi(dir.path());
        let (tx, _rx) = mpsc::bounded(256);
        let mut prompt =
            Box::pin(session.execute_streaming_with_program(&program, Vec::new(), &tx));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(prompt.as_mut().poll(&mut context), Poll::Pending));
        let pid = session
            .running_child
            .lock()
            .await
            .as_ref()
            .expect("running child")
            .id();
        let descendant =
            wait_for_pid(dir.path().join("descendant.pid"), Duration::from_secs(1)).await;
        let isolated_pgid = unsafe { libc::getpgid(pid as i32) } == pid as i32;

        let result = smol::future::or(async { Some(prompt.await) }, async {
            smol::Timer::after(Duration::from_secs(3)).await;
            None
        })
        .await;
        let exited = pid_exited(pid, Duration::from_secs(2)).await;
        let descendant_exited = match descendant {
            Some(descendant) => pid_exited(descendant, Duration::from_secs(2)).await,
            None => false,
        };
        let running = session.is_running().await.expect("running state");
        cleanup_child(&session).await;
        if !descendant_exited && let Some(descendant) = descendant {
            unsafe {
                libc::kill(descendant as i32, libc::SIGKILL);
            }
        }

        let error = result
            .expect("turn timeout remained blocked")
            .expect_err("sleeping fake pi should time out");
        assert!(error.to_string().contains("timed out after 1s"), "{error}");
        assert!(isolated_pgid, "child did not lead its own process group");
        assert!(descendant.is_some(), "fake descendant did not start");
        assert!(exited, "turn timeout left its own child running");
        assert!(
            descendant_exited,
            "turn timeout left its own descendant running"
        );
        assert!(!running, "turn timeout left running_child set");
    });
}

#[test]
fn timeout_flushes_pending_tool_output() {
    smol::block_on(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session = test_session(dir.path());
        let program = dir.path().join("pending-tool.sh");
        std::fs::write(
            &program,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"tool_execution_update\",\"toolCallId\":\"call-1\",\"partialResult\":{\"content\":[{\"type\":\"text\",\"text\":\"fatal diagnostic\"}]}}'\nsleep 30\n",
        )
        .expect("write pending tool script");
        let mut permissions = std::fs::metadata(&program)
            .expect("script metadata")
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&program, permissions).expect("make script executable");
        let (tx, rx) = mpsc::bounded(256);
        let prompt = session.execute_streaming_with_program(&program, Vec::new(), &tx);
        let result = smol::future::or(async { Some(prompt.await) }, async {
            smol::Timer::after(Duration::from_secs(3)).await;
            None
        })
        .await;
        cleanup_child(&session).await;
        let error = result
            .expect("turn timeout remained blocked")
            .expect_err("sleeping fake pi should time out");
        assert!(error.to_string().contains("timed out after 1s"), "{error}");
        let event = rx
            .try_recv()
            .expect("pending tool output was not flushed before timeout");
        assert!(
            matches!(
                event,
                PiEvent::ToolOutput { ref output, .. } if output == "fatal diagnostic"
            ),
            "unexpected event: {event:?}"
        );
    });
}

#[test]
fn timeout_full_channel_returns_original_error() {
    smol::block_on(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session = test_session(dir.path());
        let program = dir.path().join("full-channel-tool.sh");
        std::fs::write(
            &program,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"turn_start\"}'\nprintf '%s\\n' '{\"type\":\"tool_execution_update\",\"toolCallId\":\"call-1\",\"partialResult\":{\"content\":[{\"type\":\"text\",\"text\":\"tail\"}]}}'\nsleep 30\n",
        )
        .expect("write full-channel tool script");
        let mut permissions = std::fs::metadata(&program)
            .expect("script metadata")
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&program, permissions).expect("make script executable");
        let (tx, rx) = mpsc::bounded(1);
        let prompt = session.execute_streaming_with_program(&program, Vec::new(), &tx);
        let result = smol::future::or(async { Some(prompt.await) }, async {
            smol::Timer::after(Duration::from_secs(4)).await;
            None
        })
        .await;
        cleanup_child(&session).await;
        let error = result
            .expect("terminal flush blocked timeout return")
            .expect_err("sleeping fake pi should time out");
        assert!(error.to_string().contains("timed out after 1s"), "{error}");
        let event = rx.try_recv().expect("turn_start was not queued");
        assert!(
            matches!(event, PiEvent::TurnStart),
            "unexpected event: {event:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "terminal flush delivered into a full channel"
        );
    });
}

#[test]
fn child_wait_kills_own_child_after_eof_grace() {
    smol::block_on(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session = test_session(dir.path());
        let pid = spawn_sleep(&session).await;

        let wait_result = smol::future::or(
            async { Some(wait_for_child(&session.running_child).await) },
            async {
                smol::Timer::after(Duration::from_secs(3)).await;
                None
            },
        )
        .await;
        let exited = !pid_exists(pid);

        cleanup_child(&session).await;

        assert!(
            wait_result.is_some(),
            "child wait remained blocked after EOF"
        );
        assert!(wait_result.expect("wait result").is_ok());
        assert!(exited, "child wait left its own child running");
    });
}

#[test]
fn dispose_kills_and_reaps_own_child() {
    smol::block_on(async {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let session = test_session(dir.path());
        let pid = spawn_sleep(&session).await;

        let dispose_result = smol::future::or(async { Some(session.dispose().await) }, async {
            smol::Timer::after(Duration::from_secs(2)).await;
            None
        })
        .await;
        let exited = !pid_exists(pid);
        let running = session.is_running().await.expect("running state");

        cleanup_child(&session).await;

        assert!(
            dispose_result.is_some(),
            "dispose remained blocked on its own child"
        );
        assert!(
            dispose_result.expect("dispose result").is_ok(),
            "dispose failed"
        );
        assert!(exited, "dispose left its own child running");
        assert!(!running, "dispose left running_child set");
    });
}
