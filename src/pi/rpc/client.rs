use std::collections::HashMap;
use std::io;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use log::warn;
use serde_json::Value;
use smol::channel as mpsc;
use smol::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use smol::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use smol::stream::StreamExt;

use crate::error::{Result, TgpiError};

use super::types::RpcClientOptions;

const STDERR_LIMIT: usize = 8192;
const START_GRACE: Duration = Duration::from_millis(100);
const STOP_GRACE: Duration = Duration::from_secs(1);
const STDERR_GRACE: Duration = Duration::from_millis(500);

type Pending = mpsc::Sender<std::result::Result<Value, String>>;

#[derive(Default)]
struct Shared {
    pending: Mutex<HashMap<String, Pending>>,
    listeners: Mutex<Vec<mpsc::Sender<Value>>>,
    stderr: Mutex<String>,
    failure: Mutex<Option<String>>,
    exit_error: Mutex<Option<String>>,
    exit_listeners: Mutex<Vec<mpsc::Sender<()>>>,
}

impl Shared {
    fn dispatch(&self, record: Value) {
        if record.get("type").and_then(Value::as_str) == Some("response") {
            let pending = record
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| lock(&self.pending).remove(id));
            if let Some(pending) = pending {
                pending.try_send(Ok(record)).ok();
            }
            // A response without a live request is late. Never expose it as an event.
            return;
        }
        lock(&self.listeners).retain(|listener| listener.try_send(record.clone()).is_ok());
    }

    fn fail(&self, message: String) {
        let mut failure = lock(&self.failure);
        if failure.is_none() {
            *failure = Some(message.clone());
        }
        drop(failure);
        self.fail_pending(&message);
    }

    fn fail_pending(&self, message: &str) {
        for (_, pending) in lock(&self.pending).drain() {
            pending.try_send(Err(message.to_string())).ok();
        }
    }

    fn request_error(&self) -> Option<String> {
        lock(&self.exit_error)
            .clone()
            .or_else(|| lock(&self.failure).clone())
    }

    fn exit_error(&self) -> Option<String> {
        lock(&self.exit_error).clone()
    }

    fn stderr(&self) -> String {
        lock(&self.stderr).clone()
    }

    fn append_stderr(&self, text: &str) {
        let mut stderr = lock(&self.stderr);
        stderr.push_str(text);
        if stderr.len() > STDERR_LIMIT {
            let mut cut = stderr.len() - STDERR_LIMIT;
            while !stderr.is_char_boundary(cut) {
                cut -= 1;
            }
            stderr.drain(..cut);
        }
    }

    fn notify_exit(&self) {
        for listener in lock(&self.exit_listeners).drain(..) {
            listener.try_send(()).ok();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// One persistent RPC process. Clones share request IDs, events, and lifecycle.
#[derive(Clone)]
pub struct RpcClient {
    shared: Arc<Shared>,
    owners: Arc<()>,
    stdin: Arc<smol::lock::Mutex<Option<ChildStdin>>>,
    kill: mpsc::Sender<()>,
    tasks: Arc<Mutex<Vec<smol::Task<()>>>>,
    next_id: Arc<AtomicU64>,
    request_timeout: Duration,
    stop_lock: Arc<smol::lock::Mutex<()>>,
}

impl RpcClient {
    pub async fn start(options: RpcClientOptions) -> Result<Self> {
        let mut command = Command::new(&options.program);
        command.args(["--mode", "rpc"]);
        if let Some(provider) = &options.provider {
            command.args(["--provider", provider]);
        }
        if let Some(model) = &options.model {
            command.args(["--model", model]);
        }
        if let Some(path) = &options.session_path {
            command.arg("--session").arg(path);
        }
        command.args(&options.args);
        for (key, value) in &options.env {
            command.env(key, value);
        }
        if let Some(cwd) = &options.cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            TgpiError::PiProcess(format!("failed to spawn pi RPC: {error}"))
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            TgpiError::PiProcess("pi RPC did not provide stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            TgpiError::PiProcess("pi RPC did not provide stdout".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            TgpiError::PiProcess("pi RPC did not provide stderr".to_string())
        })?;

        let shared = Arc::new(Shared::default());
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let (kill, kill_rx) = mpsc::bounded(1);
        let (stderr_done, stderr_done_rx) = mpsc::bounded(1);
        lock(&tasks).push(smol::spawn(read_records(stdout, shared.clone())));
        lock(&tasks).push(smol::spawn(read_stderr(
            stderr,
            shared.clone(),
            stderr_done,
        )));
        lock(&tasks).push(smol::spawn(wait_for_exit(
            child,
            kill_rx,
            stderr_done_rx,
            shared.clone(),
        )));

        let client = Self {
            shared,
            owners: Arc::new(()),
            stdin: Arc::new(smol::lock::Mutex::new(Some(stdin))),
            kill,
            tasks,
            next_id: Arc::new(AtomicU64::new(0)),
            request_timeout: options.request_timeout,
            stop_lock: Arc::new(smol::lock::Mutex::new(())),
        };
        smol::Timer::after(START_GRACE).await;
        if let Some(error) = client.exit_error() {
            client.stop().await;
            return Err(TgpiError::PiProcess(error));
        }
        Ok(client)
    }

    /// Subscribe to session events. Response records never appear here.
    pub fn subscribe(&self) -> mpsc::Receiver<Value> {
        let (sender, receiver) = mpsc::unbounded();
        lock(&self.shared.listeners).push(sender);
        receiver
    }

    pub fn stderr(&self) -> String {
        self.shared.stderr()
    }

    pub fn exit_error(&self) -> Option<String> {
        self.shared.exit_error()
    }

    async fn write_line(&self, line: &str) -> Result<()> {
        if let Some(error) = self.shared.request_error() {
            return Err(TgpiError::PiProcess(error));
        }
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| {
            TgpiError::PiProcess("pi RPC client is stopped".to_string())
        })?;
        let written = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        }
        .await;
        written.map_err(|error| {
            let message = self.shared.request_error().unwrap_or_else(|| {
                format!("pi RPC stdin is not writable: {error}. Stderr: {}", self.stderr())
            });
            TgpiError::PiProcess(message)
        })
    }

    pub(crate) async fn request(&self, command: Value) -> Result<Value> {
        self.request_with_timeout(command, self.request_timeout).await
    }

    pub(crate) async fn request_with_timeout(
        &self,
        mut command: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let kind = command
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .ok_or_else(|| TgpiError::PiProcess("RPC command has no type".to_string()))?
            .to_string();
        if !command.is_object() {
            return Err(TgpiError::PiProcess("RPC command is not an object".to_string()));
        }
        let id = format!("req_{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        command["id"] = Value::String(id.clone());
        let (sender, receiver) = mpsc::bounded(1);
        lock(&self.shared.pending).insert(id.clone(), sender);
        let line = format!("{command}\n");
        if let Err(error) = self.write_line(&line).await {
            lock(&self.shared.pending).remove(&id);
            return Err(error);
        }

        let received = smol::future::or(
            async { Some(receiver.recv().await) },
            async {
                smol::Timer::after(timeout).await;
                None
            },
        )
        .await;
        match received {
            Some(Ok(Ok(response))) => parse_response(&kind, response),
            Some(Ok(Err(message))) => Err(TgpiError::PiProcess(message)),
            Some(Err(_)) => Err(TgpiError::PiProcess(
                self.shared
                    .request_error()
                    .unwrap_or_else(|| "pi RPC client stopped".to_string()),
            )),
            None => {
                lock(&self.shared.pending).remove(&id);
                Err(TgpiError::PiProcess(format!(
                    "Timeout waiting for response to {kind}. Stderr: {}",
                    self.stderr()
                )))
            }
        }
    }

    async fn wait_exit(&self) -> std::result::Result<(), String> {
        if self.shared.exit_error().is_some() {
            return Ok(());
        }
        let receiver = {
            let (sender, receiver) = mpsc::bounded(1);
            let mut listeners = lock(&self.shared.exit_listeners);
            if self.shared.exit_error().is_some() {
                return Ok(());
            }
            listeners.push(sender);
            receiver
        };
        receiver
            .recv()
            .await
            .map_err(|_| "pi RPC exit notification dropped".to_string())
    }

    /// Close stdin, confirm process termination, then reap I/O tasks.
    pub async fn stop(&self) {
        let _stop = self.stop_lock.lock().await;
        self.stdin.lock().await.take();
        let exited = smol::future::or(
            async { Some(self.wait_exit().await) },
            async {
                smol::Timer::after(STOP_GRACE).await;
                None
            },
        )
        .await;
        if exited.is_none() {
            self.kill.try_send(()).ok();
            self.wait_exit().await.ok();
        }

        let tasks = std::mem::take(&mut *lock(&self.tasks));
        let reaped = smol::future::or(
            async {
                for task in tasks {
                    task.await;
                }
                Some(())
            },
            async {
                smol::Timer::after(STOP_GRACE).await;
                None
            },
        )
        .await;
        if reaped.is_none() {
            warn!("pi RPC I/O tasks did not stop within one second");
        }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.owners) == 1 {
            self.kill.try_send(()).ok();
            // Task handles cancel on drop. Let the wait task consume the kill
            // signal, reap the child, and publish the confirmed exit status.
            for task in lock(&self.tasks).drain(..) {
                task.detach();
            }
        }
    }
}

fn parse_response(kind: &str, response: Value) -> Result<Value> {
    if response.get("command").and_then(Value::as_str) != Some(kind) {
        return Err(TgpiError::PiProcess(format!(
            "RPC response command mismatch for {kind}: {response}"
        )));
    }
    match response.get("success").and_then(Value::as_bool) {
        Some(true) => Ok(response.get("data").cloned().unwrap_or(Value::Null)),
        Some(false) => {
            let message = response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Unknown RPC error");
            Err(TgpiError::PiSession(format!("RPC {kind} failed: {message}")))
        }
        None => Err(TgpiError::PiProcess(format!(
            "RPC response has no success flag: {response}"
        ))),
    }
}

async fn read_records(stdout: ChildStdout, shared: Arc<Shared>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next().await {
        match line {
            Ok(line) if line.trim().is_empty() => {}
            Ok(line) => match serde_json::from_str::<Value>(&line) {
                Ok(record) => shared.dispatch(record),
                Err(error) => warn!("ignoring invalid pi RPC output: error={error} line={line:?}"),
            },
            Err(error) => {
                shared.fail(format!("failed to read pi RPC stdout: {error}"));
                return;
            }
        }
    }
    // Clean EOF is reported by wait_for_exit with the real status and stderr.
}

async fn read_stderr(
    mut stderr: ChildStderr,
    shared: Arc<Shared>,
    done: mpsc::Sender<()>,
) {
    let mut buffer = [0_u8; 8192];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                let text = String::from_utf8_lossy(&buffer[..read]);
                shared.append_stderr(&text);
                if !text.trim().is_empty() {
                    warn!("pi RPC stderr: {}", text.trim_end());
                }
            }
            Err(error) => {
                shared.fail(format!("failed to read pi RPC stderr: {error}"));
                break;
            }
        }
    }
    done.try_send(()).ok();
}

async fn wait_for_exit(
    mut child: Child,
    kill: mpsc::Receiver<()>,
    stderr_done: mpsc::Receiver<()>,
    shared: Arc<Shared>,
) {
    let first = smol::future::or(
        async { Some(child.status().await) },
        async {
            kill.recv().await.ok();
            None
        },
    )
    .await;
    let status = match first {
        Some(status) => status,
        None => {
            child.kill().ok();
            child.status().await
        }
    };
    let _ = smol::future::or(
        async { Some(stderr_done.recv().await) },
        async {
            smol::Timer::after(STDERR_GRACE).await;
            None
        },
    )
    .await;
    let message = exit_message(status, &shared.stderr());
    *lock(&shared.exit_error) = Some(message.clone());
    shared.fail(message);
    shared.notify_exit();
}

fn exit_message(status: io::Result<ExitStatus>, stderr: &str) -> String {
    match status {
        Ok(status) => {
            let code = status
                .code()
                .map_or_else(|| "null".to_string(), |code| code.to_string());
            #[cfg(unix)]
            let signal = {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map_or_else(
                    || "null".to_string(),
                    |signal| format!("SIG{signal}"),
                )
            };
            #[cfg(not(unix))]
            let signal = "null".to_string();
            format!("Agent process exited (code={code} signal={signal}). Stderr: {stderr}")
        }
        Err(error) => format!("Agent process wait failed: {error}. Stderr: {stderr}"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::json;
    use smol::channel as mpsc;

    use super::*;

    #[test]
    fn responses_are_demultiplexed_and_late_responses_dropped() {
        let shared = Shared::default();
        let (pending_tx, pending_rx) = mpsc::bounded(1);
        lock(&shared.pending).insert("req_1".to_string(), pending_tx);
        let (events_tx, events_rx) = mpsc::unbounded();
        lock(&shared.listeners).push(events_tx);

        shared.dispatch(json!({
            "id": "req_1",
            "type": "response",
            "command": "get_state",
            "success": true,
            "data": {}
        }));
        assert!(pending_rx.try_recv().is_ok());

        shared.dispatch(json!({
            "id": "req_1",
            "type": "response",
            "command": "get_state",
            "success": true,
            "data": {"late": true}
        }));
        assert!(events_rx.try_recv().is_err());

        shared.dispatch(json!({"type": "agent_settled", "aborted": false}));
        assert_eq!(
            events_rx.try_recv().expect("session event")["type"],
            "agent_settled"
        );
    }

    #[test]
    fn dropping_the_last_client_kills_the_process() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let program = dir.path().join("sleep.sh");
        let pid_path = dir.path().join("child.pid");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"{}\"\nexec sleep 30\n",
                pid_path.display()
            ),
        )
        .expect("write script");
        let mut permissions = std::fs::metadata(&program)
            .expect("script metadata")
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&program, permissions).expect("make script executable");

        smol::block_on(async {
            let client = RpcClient::start(RpcClientOptions {
                program,
                request_timeout: Duration::from_millis(100),
                ..RpcClientOptions::default()
            })
            .await
            .expect("start RPC client");
            let shared = client.shared.clone();
            drop(client);

            let deadline = Instant::now() + Duration::from_secs(2);
            while lock(&shared.exit_error).is_none() && Instant::now() < deadline {
                smol::Timer::after(Duration::from_millis(10)).await;
            }
            let exited = lock(&shared.exit_error).is_some();
            if !exited {
                let pid = std::fs::read_to_string(&pid_path)
                    .expect("child pid")
                    .trim()
                    .parse::<i32>()
                    .expect("numeric child pid");
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            assert!(exited, "RPC process survived its last client");
        });
    }
}
