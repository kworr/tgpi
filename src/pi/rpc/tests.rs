#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::*;
use crate::pi::process::{pid_exited, wait_for_pid};

const FAKE_RPC: &str = r#"
printf 'fake stderr\n' >&2
while IFS= read -r line; do
    printf '%s\n' "$line" >> rpc-commands.jsonl
    rest=${line#*\"id\":\"}
    id=${rest%%\"*}
    case "$line" in
        *'"type":"set_steering_mode"'*)
            printf '{"id":"%s","type":"response","command":"set_steering_mode","success":true}\n' "$id" ;;
        *'"type":"get_state"'*)
            printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"session-1","sessionFile":"/tmp/session.jsonl","sessionName":null,"isStreaming":false,"model":{"id":"m","provider":"p"}}}\n' "$id" ;;
        *'"type":"prompt"'*)
            printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"hello"}}\n'
            printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started","agentInvoked":true}}\n' "$id"
            printf '{"type":"agent_settled","aborted":false}\n' ;;
        *'"type":"steer"'*)
            printf '{"id":"%s","type":"response","command":"steer","success":true,"data":{"disposition":"queued"}}\n' "$id" ;;
        *'"type":"clear_queue"'*)
            printf '{"id":"%s","type":"response","command":"clear_queue","success":true,"data":{"steering":["old"],"followUp":[]}}\n' "$id" ;;
        *'"type":"abort"'*)
            printf '{"id":"%s","type":"response","command":"abort","success":true}\n' "$id" ;;
        *'"type":"new_session"'*)
            printf '{"id":"%s","type":"response","command":"new_session","success":true,"data":{"cancelled":false}}\n' "$id" ;;
        *'"type":"switch_session"'*)
            printf '{"id":"%s","type":"response","command":"switch_session","success":true,"data":{"cancelled":false}}\n' "$id" ;;
        *'"type":"set_model"'*)
            printf '{"id":"%s","type":"response","command":"set_model","success":true,"data":{"id":"m","provider":"p"}}\n' "$id" ;;
        *'"type":"get_session_stats"'*)
            printf '{"id":"%s","type":"response","command":"get_session_stats","success":true,"data":{"sessionId":"session-1","totalMessages":2}}\n' "$id" ;;
        *'"type":"get_entries"'*)
            printf '{"id":"%s","type":"response","command":"get_entries","success":true,"data":{"entries":[],"leafId":null}}\n' "$id" ;;
        *'"type":"get_tree"'*)
            printf '{"id":"%s","type":"response","command":"get_tree","success":true,"data":{"tree":[],"leafId":null}}\n' "$id" ;;
        *)
            printf '{"id":"%s","type":"response","success":false,"error":"unexpected command"}\n' "$id" ;;
    esac
done
"#;

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let write = "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$2\" && chmod 755 \"$2\"";
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", write, "sh", body, path.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(status.success());
    path
}

fn options(dir: &Path, program: PathBuf) -> RpcClientOptions {
    RpcClientOptions {
        program,
        cwd: Some(dir.to_path_buf()),
        request_timeout: Duration::from_secs(1),
        ..RpcClientOptions::default()
    }
}

#[test]
fn image_blocks_validate_mime_and_base64() {
    let image = RpcImage::from_bytes(b"png", "image/jpg").expect("JPEG image");
    assert_eq!(image.mime_type(), "image/jpeg");
    assert_eq!(image.data(), "cG5n");
    assert!(RpcImage::from_bytes(b"png", "text/plain").is_err());
    assert!(RpcImage::from_base64("%%%", "image/png").is_err());
}

#[test]
fn commands_events_images_and_shutdown_work_against_fake_rpc() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let program = script(dir.path(), "fake-rpc.sh", FAKE_RPC);
    smol::block_on(async {
        let client = RpcClient::start(options(dir.path(), program))
            .await
            .expect("start fake RPC");
        client
            .set_steering_mode(QueueMode::OneAtATime)
            .await
            .expect("steering mode");
        let state = client.get_state().await.expect("session state");
        assert_eq!(state.session_id, "session-1");
        assert_eq!(state.session_file.as_deref(), Some("/tmp/session.jsonl"));
        assert_eq!(state.model.expect("model").id, "m");

        let image = RpcImage::from_bytes(b"png", "image/png").expect("image");
        let events = client
            .prompt_and_wait("hello", vec![image], Duration::from_secs(1))
            .await
            .expect("prompt events");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "message_update");
        assert_eq!(events[1]["type"], "agent_settled");
        assert_eq!(
            client.steer("next", Vec::new()).await.expect("steer"),
            PromptDisposition::Queued
        );
        client.abort().await.expect("clear queue and abort");
        assert!(!client.new_session(None).await.expect("new session"));
        assert!(
            !client
                .switch_session(Path::new("/tmp/session.jsonl"))
                .await
                .expect("switch session")
        );
        assert_eq!(client.set_model("p", "m").await.expect("model").id, "m");
        assert_eq!(
            client.get_session_stats().await.expect("stats")["totalMessages"],
            2
        );
        assert_eq!(
            client.get_entries(None).await.expect("entries")["entries"],
            serde_json::json!([])
        );
        assert_eq!(
            client.get_tree().await.expect("tree")["tree"],
            serde_json::json!([])
        );
        client.stop().await;

        assert!(client.stderr().contains("fake stderr"));
        assert!(client.get_state().await.is_err());
        let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
            .expect("command log");
        let prompt = log
            .lines()
            .find(|line| line.contains("\"type\":\"prompt\""))
            .expect("prompt command");
        let prompt: Value = serde_json::from_str(prompt).expect("prompt JSON");
        assert_eq!(prompt["images"][0]["mimeType"], "image/png");
        assert_eq!(prompt["images"][0]["data"], "cG5n");
        assert!(log.contains("\"mode\":\"one-at-a-time\""));
        assert!(log.contains("\"sessionPath\":\"/tmp/session.jsonl\""));
        assert!(
            log.find("\"type\":\"clear_queue\"")
                .zip(log.find("\"type\":\"abort\""))
                .is_some_and(|(clear, abort)| clear < abort)
        );
    });
}

#[test]
fn turn_deadline_aborts_instead_of_waiting_for_request_timeout() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let body = FAKE_RPC.replace(
        "            printf '{\"type\":\"agent_settled\",\"aborted\":false}\\n' ;;",
        "            ;;",
    );
    assert_ne!(body, FAKE_RPC);
    let program = script(dir.path(), "no-settled.sh", &body);
    smol::block_on(async {
        let client = RpcClient::start(options(dir.path(), program))
            .await
            .expect("start fake RPC");
        let error = client
            .prompt_and_wait("hello", Vec::new(), Duration::from_millis(20))
            .await
            .expect_err("turn deadline");
        assert!(error.to_string().contains("agent_settled"), "{error}");
        client.stop().await;
        let log = std::fs::read_to_string(dir.path().join("rpc-commands.jsonl"))
            .expect("command log");
        assert!(log.contains("\"type\":\"abort\""));
    });
}

#[test]
fn writer_progresses_while_prompt_future_is_not_polled() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let body = FAKE_RPC.replacen(
        "while IFS= read -r line; do",
        "sleep 0.2\nwhile IFS= read -r line; do",
        1,
    );
    assert_ne!(body, FAKE_RPC);
    let program = script(dir.path(), "slow-reader.sh", &body);
    smol::block_on(async {
        let client = RpcClient::start(options(dir.path(), program))
            .await
            .expect("start fake RPC");
        let message = "x".repeat(256 * 1024);
        let mut prompt = Box::pin(client.prompt(&message, Vec::new()));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(prompt.as_mut().poll(&mut context), Poll::Pending));

        let state = smol::future::or(
            async { Some(client.get_state().await) },
            async {
                smol::Timer::after(Duration::from_secs(2)).await;
                None
            },
        )
        .await
        .expect("writer remained blocked behind the unpolled prompt")
        .expect("get_state after independent writer progress");
        assert_eq!(state.session_id, "session-1");

        let disposition = smol::future::or(
            async { Some(prompt.await) },
            async {
                smol::Timer::after(Duration::from_secs(2)).await;
                None
            },
        )
        .await
        .expect("prompt did not finish")
        .expect("prompt response");
        assert_eq!(disposition, PromptDisposition::Started);
        client.stop().await;
    });
}

async fn non_reading_client(dir: &Path) -> RpcClient {
    let program = script(dir, "non-reading.sh", "exec sleep 30");
    let mut options = options(dir, program);
    options.request_timeout = Duration::from_millis(500);
    RpcClient::start(options)
        .await
        .expect("start non-reading RPC")
}

async fn exit_observed(client: &RpcClient, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while client.exit_error().is_none() && Instant::now() < deadline {
        smol::Timer::after(Duration::from_millis(10)).await;
    }
    client.exit_error().is_some()
}

#[test]
fn queued_write_timeout_preserves_child_until_inflight_drop() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    smol::block_on(async {
        let client = non_reading_client(dir.path()).await;
        let message = "x".repeat(256 * 1024);
        let mut prompt = Box::pin(client.prompt(&message, Vec::new()));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(prompt.as_mut().poll(&mut context), Poll::Pending));

        let result = smol::future::or(
            async { Some(client.abort().await) },
            async {
                smol::Timer::after(Duration::from_secs(3)).await;
                None
            },
        )
        .await
        .expect("abort remained blocked on stdin")
        .expect_err("abort should time out");
        assert!(result.to_string().contains("Timeout writing"), "{result}");
        let preserved_before_drop = client.exit_error().is_none();

        drop(prompt);
        let exited = exit_observed(&client, Duration::from_secs(2)).await;
        assert_eq!(client.pending_len(), 0);
        client.stop().await;

        assert!(
            preserved_before_drop,
            "queued abort timeout killed the shared child"
        );
        assert!(exited, "dropping in-flight write did not reap its child");
    });
}

#[test]
fn inflight_write_timeout_kills_only_own_child() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let other_dir = tempfile::TempDir::new().expect("other temp dir");
    smol::block_on(async {
        let program = script(
            dir.path(),
            "non-reading-tree.sh",
            "printf '%s\\n' \"$$\" > shell.pid\nsleep 30 &\nprintf '%s\\n' \"$!\" > descendant.pid\nwait",
        );
        let mut client_options = options(dir.path(), program);
        client_options.request_timeout = Duration::from_millis(500);
        let client = RpcClient::start(client_options)
            .await
            .expect("start non-reading tree RPC");
        let other_program = script(other_dir.path(), "other-rpc.sh", FAKE_RPC);
        let other = RpcClient::start(options(other_dir.path(), other_program))
            .await
            .expect("start other RPC");
        let message = "x".repeat(256 * 1024);

        let result = client.prompt(&message, Vec::new()).await;
        let shell = wait_for_pid(dir.path().join("shell.pid"), Duration::from_secs(1)).await;
        let descendant =
            wait_for_pid(dir.path().join("descendant.pid"), Duration::from_secs(1)).await;
        let isolated_pgid = shell.is_some_and(|pid| unsafe { libc::getpgid(pid as i32) } == pid as i32);
        let exited = exit_observed(&client, Duration::from_secs(2)).await;
        let descendant_exited = match descendant {
            Some(descendant) => pid_exited(descendant, Duration::from_secs(2)).await,
            None => false,
        };
        let other_state = other.get_state().await;
        other.stop().await;
        client.stop().await;
        if !exited
            && let Some(shell) = shell
        {
            unsafe {
                libc::kill(shell as i32, libc::SIGKILL);
            }
        }
        if !descendant_exited
            && let Some(descendant) = descendant
        {
            unsafe {
                libc::kill(descendant as i32, libc::SIGKILL);
            }
        }

        let error = result.expect_err("in-flight write should time out");
        assert!(error.to_string().contains("Timeout writing"), "{error}");
        assert!(isolated_pgid, "RPC child did not lead its own process group");
        assert!(descendant.is_some(), "fake descendant did not start");
        assert!(exited, "in-flight write timeout did not reap its child");
        assert!(
            descendant_exited,
            "in-flight write timeout left its descendant running"
        );
        assert!(
            other_state.is_ok(),
            "own child timeout affected another RPC client"
        );
        assert_eq!(client.pending_len(), 0);
    });
}

#[test]
fn stop_ack_deadline_kills_non_reading_child() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    smol::block_on(async {
        let client = non_reading_client(dir.path()).await;
        let message = "x".repeat(256 * 1024);
        let mut prompt = Box::pin(client.prompt(&message, Vec::new()));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(prompt.as_mut().poll(&mut context), Poll::Pending));

        let stopped = smol::future::or(
            async {
                client.stop().await;
                Some(())
            },
            async {
                smol::Timer::after(Duration::from_secs(4)).await;
                None
            },
        )
        .await;
        assert!(stopped.is_some(), "stop remained blocked on writer ack");
        assert!(
            client.exit_error().is_some(),
            "child did not exit after stop"
        );
        drop(prompt);
    });
}

#[test]
fn dropping_request_removes_pending_entry() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    smol::block_on(async {
        let client = non_reading_client(dir.path()).await;
        let mut request = Box::pin(client.get_state());
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(request.as_mut().poll(&mut context), Poll::Pending));
        assert_eq!(client.pending_len(), 1);
        drop(request);
        assert_eq!(client.pending_len(), 0);
        client.stop().await;
    });
}

#[test]
fn dropping_queued_request_skips_write_and_preserves_child() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let body = r#"
sleep 0.2
while IFS= read -r line; do
    printf '%s\n' "$line" >> rpc-commands.jsonl
    rest=${line#*\"id\":\"}
    id=${rest%%\"*}
    case "$line" in
        *'"type":"prompt"'*)
            printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started","agentInvoked":true}}\n' "$id" ;;
        *'"type":"get_state"'*)
            printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"session","sessionFile":"/tmp/session.jsonl","sessionName":null,"isStreaming":false,"model":{"id":"m","provider":"p"}}}\n' "$id" ;;
    esac
done
"#;
    let program = script(dir.path(), "delayed-reader.sh", body);
    smol::block_on(async {
        let client = RpcClient::start(options(dir.path(), program))
            .await
            .expect("start delayed-reader RPC");
        let mut context = Context::from_waker(Waker::noop());

        let message = "x".repeat(256 * 1024);
        let mut first = Box::pin(client.prompt(&message, Vec::new()));
        assert!(matches!(first.as_mut().poll(&mut context), Poll::Pending));
        smol::Timer::after(Duration::from_millis(50)).await;

        let mut second = Box::pin(client.get_state());
        assert!(matches!(second.as_mut().poll(&mut context), Poll::Pending));
        assert_eq!(client.pending_len(), 2);
        drop(second);
        assert_eq!(client.pending_len(), 1);

        let first = smol::future::or(async { Some(first.await) }, async {
            smol::Timer::after(Duration::from_secs(2)).await;
            None
        })
        .await
        .expect("first prompt remained blocked")
        .expect("first prompt failed");
        assert_eq!(first, PromptDisposition::Started);
        client
            .get_state()
            .await
            .expect("next request after dropped write");
        client.stop().await;

        let log =
            std::fs::read_to_string(dir.path().join("rpc-commands.jsonl")).expect("command log");
        let requests: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).expect("request JSON"))
            .collect();
        assert!(requests.iter().any(|request| request["id"] == "req_1"));
        assert!(!requests.iter().any(|request| request["id"] == "req_2"));
        assert!(requests.iter().any(|request| request["id"] == "req_3"));
    });
}

#[test]
fn write_failure_reaps_own_child_after_writer_loop_ends() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let program = script(dir.path(), "closed-stdin.sh", "exec 0<&-\nexec sleep 30");
    smol::block_on(async {
        let client = RpcClient::start(options(dir.path(), program))
            .await
            .expect("start closed-stdin RPC");
        let result = client.get_state().await;
        assert!(result.is_err(), "write to closed stdin should fail");

        let exited = exit_observed(&client, Duration::from_secs(2)).await;
        client.stop().await;

        assert!(exited, "child survived writer loop termination");
        assert_eq!(client.pending_len(), 0);
    });
}

#[test]
fn response_timeout_preserves_child_and_ignores_late_response() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let body = r#"
count=0
while IFS= read -r line; do
    count=$((count + 1))
    rest=${line#*\"id\":\"}
    id=${rest%%\"*}
    if [ "$count" -eq 1 ]; then
        sleep 0.1
    fi
    printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"session-%s","sessionFile":"/tmp/session.jsonl","sessionName":null,"isStreaming":false,"model":{"id":"m","provider":"p"}}}\n' "$id" "$count"
done
"#;
    let program = script(dir.path(), "late-response.sh", body);
    smol::block_on(async {
        let client = RpcClient::start(options(dir.path(), program))
            .await
            .expect("start late-response RPC");
        let first = client
            .request_with_timeout(
                serde_json::json!({"type": "get_state"}),
                Duration::from_millis(20),
            )
            .await
            .expect_err("first request should time out");
        assert!(first.to_string().contains("Timeout"), "{first}");

        let second = client.get_state().await;
        client.stop().await;

        assert_eq!(
            second
                .expect("neighbor request should survive timeout")
                .session_id,
            "session-2"
        );
        assert_eq!(client.pending_len(), 0);
    });
}

#[test]
fn request_timeout_and_process_exit_are_distinct_errors() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    smol::block_on(async {
        let silent = script(dir.path(), "silent.sh", "cat > /dev/null");
        let mut silent_options = options(dir.path(), silent);
        silent_options.request_timeout = Duration::from_millis(20);
        let client = RpcClient::start(silent_options).await.expect("start silent");
        let error = client.get_state().await.expect_err("request timeout");
        assert!(error.to_string().contains("Timeout"), "{error}");
        client.stop().await;

        let exiting = script(
            dir.path(),
            "exit.sh",
            "read line\necho bye >&2\nexit 43",
        );
        let client = RpcClient::start(options(dir.path(), exiting))
            .await
            .expect("start exiting");
        let error = client.get_state().await.expect_err("process exit");
        assert!(error.to_string().contains("code=43"), "{error}");
        assert!(error.to_string().contains("bye"), "{error}");
        client.stop().await;
    });
}
