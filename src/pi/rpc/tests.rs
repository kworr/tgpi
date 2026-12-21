#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::*;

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
