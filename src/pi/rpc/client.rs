use stacked_errors::StackableErr;
use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use log::warn;
use serde_json::Value;
use smol::channel as mpsc;
use smol::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use smol::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use smol::stream::StreamExt;

use crate::error::{Result, pi_process, pi_session};
use crate::pi::process as process_utils;
use crate::pi::session::PromptGate;

use super::types::RpcClientOptions;

const STDERR_LIMIT: usize = 8192;
const START_GRACE: Duration = Duration::from_millis(100);
const STOP_GRACE: Duration = Duration::from_secs(1);
const STDERR_GRACE: Duration = Duration::from_millis(500);

type Pending = mpsc::Sender<Result<Value>>;

fn signal_kill(kill: &mpsc::Sender<()>, context: &str) {
    if let Err(error) = kill.try_send(()) {
        warn!("cannot signal pi RPC child kill ({context}): error={error:?}");
    }
}

struct WriteState {
    state: AtomicU8,
}

impl WriteState {
    const QUEUED: u8 = 0;
    const WRITING: u8 = 1;
    const WRITTEN: u8 = 2;
    const CANCELLED: u8 = 3;
    const WRITING_CANCELLED: u8 = 4;

    fn start(&self) -> bool {
        self.state
            .compare_exchange(
                Self::QUEUED,
                Self::WRITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn finish(&self) {
        if let Err(state) =
            self.state
                .try_update(Ordering::AcqRel, Ordering::Acquire, |state| match state {
                    Self::WRITING | Self::WRITING_CANCELLED => Some(Self::WRITTEN),
                    _ => None,
                })
        {
            warn!("unexpected RPC write state after successful write: state={state}");
        }
    }

    /// Cancel before write when possible. Return true only when a partial write
    /// may exist and the owning child must be stopped.
    fn cancel(&self) -> bool {
        matches!(
            self.state
                .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                    match state {
                        Self::QUEUED => Some(Self::CANCELLED),
                        Self::WRITING => Some(Self::WRITING_CANCELLED),
                        _ => None,
                    }
                }),
            Ok(Self::WRITING) | Err(Self::WRITING_CANCELLED)
        )
    }
}

impl Default for WriteState {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(Self::QUEUED),
        }
    }
}

enum WriterCommand {
    Write {
        line: String,
        result: mpsc::Sender<Result<()>>,
        state: Arc<WriteState>,
    },
    Stop {
        result: mpsc::Sender<()>,
    },
}

async fn write_requests(
    mut stdin: ChildStdin,
    requests: mpsc::Receiver<WriterCommand>,
    shared: Arc<Shared>,
) {
    while let Ok(command) = requests.recv().await {
        match command {
            WriterCommand::Write {
                line,
                result,
                state,
            } => {
                if !state.start() {
                    if let Err(error) = result
                        .send(Err(pi_process(
                            "pi RPC request cancelled before write".to_string(),
                        )))
                        .await
                    {
                        log::debug!("RPC request waiter dropped before cancellation: error={error}");
                    }
                    continue;
                }
                let outcome = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await
                }
                .await;
                if outcome.is_ok() {
                    state.finish();
                }
                let outcome = outcome.stack_err(crate::error::PiProcessError(
                    shared.request_error().unwrap_or_else(|| {
                        format!("pi RPC stdin is not writable. Stderr: {}", shared.stderr())
                    }),
                ));
                let failed = outcome.is_err();
                if let Err(error) = result.send(outcome).await {
                    warn!("RPC request waiter dropped before write result: error={error}");
                }
                if failed {
                    return;
                }
            }
            WriterCommand::Stop { result } => {
                drop(stdin);
                if let Err(error) = result.send(()).await {
                    warn!("RPC stop waiter dropped before acknowledgement: error={error}");
                }
                return;
            }
        }
    }
}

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
            if let Some(pending) = pending
                && let Err(error) = pending.try_send(Ok(record))
            {
                log::debug!("RPC response receiver dropped before delivery: error={error:?}");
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
            if let Err(error) = pending.try_send(Err(pi_process(message.to_string()))) {
                log::debug!("RPC failure receiver dropped before delivery: error={error:?}");
            }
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
            if let Err(error) = listener.try_send(()) {
                log::debug!("RPC exit listener dropped before notification: error={error:?}");
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

struct PendingRequest {
    shared: Arc<Shared>,
    id: String,
    write_state: Arc<WriteState>,
    kill: mpsc::Sender<()>,
}

impl PendingRequest {
    fn new(
        shared: &Arc<Shared>,
        id: String,
        sender: Pending,
        write_state: Arc<WriteState>,
        kill: mpsc::Sender<()>,
    ) -> Self {
        lock(&shared.pending).insert(id.clone(), sender);
        Self {
            shared: shared.clone(),
            id,
            write_state,
            kill,
        }
    }
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        if self.write_state.cancel() {
            // Only our own child can have a partial line. Queued and fully
            // written requests never kill the shared process.
            signal_kill(&self.kill, "cancelled request");
        }
        lock(&self.shared.pending).remove(&self.id);
    }
}

/// One persistent RPC process. Clones share request IDs, events, and lifecycle.
#[derive(Clone)]
pub struct RpcClient {
    shared: Arc<Shared>,
    owners: Arc<()>,
    writer: mpsc::Sender<WriterCommand>,
    kill: mpsc::Sender<()>,
    tasks: Arc<Mutex<Vec<smol::Task<()>>>>,
    next_id: Arc<AtomicU64>,
    request_timeout: Duration,
    stop_lock: Arc<smol::lock::Mutex<()>>,
}

impl RpcClient {
    pub async fn start(options: RpcClientOptions) -> Result<Self> {
        let mut command = process_utils::command(&options.program);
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
        let mut child = command.spawn().stack_err(crate::error::PiProcessError(
            "failed to spawn pi RPC".to_string(),
        ))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| pi_process("pi RPC did not provide stdin"))
            .stack()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| pi_process("pi RPC did not provide stdout"))
            .stack()?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| pi_process("pi RPC did not provide stderr"))
            .stack()?;

        let shared = Arc::new(Shared::default());
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let (writer, writer_rx) = mpsc::unbounded();
        lock(&tasks).push(smol::spawn(write_requests(
            stdin,
            writer_rx,
            shared.clone(),
        )));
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
            writer,
            kill,
            tasks,
            next_id: Arc::new(AtomicU64::new(0)),
            request_timeout: options.request_timeout,
            stop_lock: Arc::new(smol::lock::Mutex::new(())),
        };
        smol::Timer::after(START_GRACE).await;
        if let Some(error) = client.exit_error() {
            client.stop().await;
            return Err(pi_process(error));
        }
        Ok(client)
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        lock(&self.shared.pending).len()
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

    fn enqueue_write(
        &self,
        line: String,
        state: Arc<WriteState>,
    ) -> Result<mpsc::Receiver<Result<()>>> {
        if let Some(error) = self.shared.request_error() {
            return Err(pi_process(error));
        }
        let (result, receiver) = mpsc::bounded(1);
        self.writer
            .try_send(WriterCommand::Write {
                line,
                result,
                state,
            })
            .map_err(|_| {
                pi_process(
                    self.shared
                        .request_error()
                        .unwrap_or_else(|| "pi RPC writer is stopped".to_string()),
                )
            })
            .stack()?;
        Ok(receiver)
    }

    pub(crate) async fn request(&self, command: Value) -> Result<Value> {
        self.request_with_timeout(command, self.request_timeout)
            .await
    }

    pub(crate) async fn request_with_timeout(
        &self,
        command: Value,
        timeout: Duration,
    ) -> Result<Value> {
        Ok(self
            .request_inner(command, timeout, None)
            .await?
            .unwrap_or(Value::Null))
    }

    pub(crate) async fn request_gated(
        &self,
        command: Value,
        gate: &PromptGate,
    ) -> Result<Option<Value>> {
        self.request_inner(command, self.request_timeout, Some(gate))
            .await
    }

    async fn request_inner(
        &self,
        mut command: Value,
        timeout: Duration,
        gate: Option<&PromptGate>,
    ) -> Result<Option<Value>> {
        let kind = command
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .ok_or_else(|| pi_process("RPC command has no type"))
            .stack()?
            .to_string();
        if !command.is_object() {
            return Err(pi_process("RPC command is not an object"));
        }
        let deadline = Instant::now() + timeout;
        let id = format!("req_{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        command["id"] = Value::String(id.clone());
        let (sender, receiver) = mpsc::bounded(1);
        let line = format!("{command}\n");
        let (_pending, written) = {
            let _submission_guard = gate.map(|gate| gate.lock());
            if let Some(gate) = gate
                && !gate.try_submit()
            {
                return Ok(None);
            }
            let write_state = Arc::new(WriteState::default());
            let pending = PendingRequest::new(
                &self.shared,
                id.clone(),
                sender,
                write_state.clone(),
                self.kill.clone(),
            );
            let written = self.enqueue_write(line, write_state)?;
            (pending, written)
        };
        let write_finished = smol::future::or(async { Some(written.recv().await) }, async {
            smol::Timer::after(deadline.saturating_duration_since(Instant::now())).await;
            None
        })
        .await;
        let Some(write_finished) = write_finished else {
            // Dropping the pending guard cancels a queued write. It kills our
            // own child only when this request already reached WRITING.
            return Err(pi_process(format!(
                "Timeout writing {kind}. Stderr: {}",
                self.stderr()
            )));
        };
        match write_finished {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(pi_process("pi RPC writer stopped"));
            }
        }

        let received = smol::future::or(async { Some(receiver.recv().await) }, async {
            smol::Timer::after(deadline.saturating_duration_since(Instant::now())).await;
            None
        })
        .await;
        match received {
            Some(Ok(Ok(response))) => parse_response(&kind, response).map(Some),
            Some(Ok(Err(error))) => Err(error),
            Some(Err(_)) => Err(pi_process(
                self.shared
                    .request_error()
                    .unwrap_or_else(|| "pi RPC client stopped".to_string()),
            )),
            None => {
                // The command may already have run. Drop only our pending waiter;
                // a late response is discarded by request ID. Killing the shared
                // child here would also cancel unrelated requests.
                Err(pi_process(format!(
                    "Timeout waiting for response to {kind}. Stderr: {}",
                    self.stderr()
                )))
            }
        }
    }

    async fn wait_exit(&self) -> Result<()> {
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
            .map_err(|_| pi_process("pi RPC exit notification dropped"))
    }

    /// Close stdin, confirm process termination, then reap I/O tasks.
    pub async fn stop(&self) {
        let _stop = self.stop_lock.lock().await;
        let (stopped, wait_stopped) = mpsc::bounded(1);
        match self.writer.try_send(WriterCommand::Stop { result: stopped }) {
            Ok(()) => {
                let acknowledged =
                    smol::future::or(async { Some(wait_stopped.recv().await) }, async {
                        smol::Timer::after(STOP_GRACE).await;
                        None
                    })
                    .await;
                if acknowledged.is_none() {
                    signal_kill(&self.kill, "writer stop timeout");
                }
            }
            Err(error) => warn!("cannot stop pi RPC writer: error={error:?}"),
        }
        let exited = smol::future::or(async { Some(self.wait_exit().await) }, async {
            smol::Timer::after(STOP_GRACE).await;
            None
        })
        .await;
        if exited.is_none() {
            signal_kill(&self.kill, "stop timeout");
            if let Err(error) = self.wait_exit().await {
                warn!("pi RPC exit notification failed after stop: error={error}");
            }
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
            signal_kill(&self.kill, "client drop");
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
        return Err(pi_process(format!(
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
            Err(pi_session(format!("RPC {kind} failed: {message}")))
        }
        None => Err(pi_process(format!(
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

async fn read_stderr(mut stderr: ChildStderr, shared: Arc<Shared>, done: mpsc::Sender<()>) {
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
    if let Err(error) = done.try_send(()) {
        log::debug!("RPC stderr completion receiver dropped: error={error:?}");
    }
}

async fn wait_for_exit(
    mut child: Child,
    kill: mpsc::Receiver<()>,
    stderr_done: mpsc::Receiver<()>,
    shared: Arc<Shared>,
) {
    let first = smol::future::or(async { Some(child.status().await) }, async {
        if let Err(error) = kill.recv().await {
            warn!("pi RPC kill channel closed before child exit: error={error}");
        }
        None
    })
    .await;
    let status = match first {
        Some(status) => status.stack(),
        None => match process_utils::kill(&mut child) {
            Ok(()) => child.status().await.stack(),
            Err(error) => Err(error),
        },
    };
    match smol::future::or(async { Some(stderr_done.recv().await) }, async {
        smol::Timer::after(STDERR_GRACE).await;
        None
    })
    .await
    {
        Some(Ok(())) => {}
        Some(Err(error)) => warn!("pi RPC stderr reader did not signal completion: error={error}"),
        None => warn!("timed out waiting for pi RPC stderr reader"),
    }
    let message = exit_message(status, &shared.stderr());
    *lock(&shared.exit_error) = Some(message.clone());
    shared.fail(message);
    // Drop the senders so waiting subscribers observe the closed event stream.
    lock(&shared.listeners).clear();
    shared.notify_exit();
}

fn exit_message(status: Result<ExitStatus>, stderr: &str) -> String {
    match status {
        Ok(status) => {
            let code = status
                .code()
                .map_or_else(|| "null".to_string(), |code| code.to_string());
            #[cfg(unix)]
            let signal = {
                use std::os::unix::process::ExitStatusExt;
                status
                    .signal()
                    .map_or_else(|| "null".to_string(), |signal| format!("SIG{signal}"))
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
                    // The test child leads its own process group.
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            assert!(exited, "RPC process survived its last client");
        });
    }
}
