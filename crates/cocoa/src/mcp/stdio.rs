//! Supervised newline-delimited MCP. One task owns the child and all three pipes.

use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use cocoa_tools::process_guard::ProcessGuard;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::{Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::{McpError, RESPONSE_BYTES, rpc_result};

const PENDING: usize = 4;
pub(super) const CLEANUP: Duration = Duration::from_secs(2);

/// Runtime-only executable grant. Arguments and environment are never serialized
/// or included in diagnostics. This is process isolation, not a filesystem sandbox.
#[derive(Clone)]
pub struct StdioGrant {
    executable: PathBuf,
    arguments: Vec<String>,
    directory: PathBuf,
    environment: BTreeMap<String, SecretString>,
}

impl StdioGrant {
    /// Run an absolute executable directly, without a shell, in an absolute directory.
    /// The entire environment is `PATH=/usr/bin:/bin`, `LANG=C.UTF-8`, plus these
    /// explicit overrides. Nothing is inherited from Cocoa, including HOME, provider
    /// credentials, stdin or stdout. No filesystem or process access occurs here.
    ///
    /// # Errors
    /// Reject paths that are non-UTF-8, relative, contain NUL or exceed 4096 bytes;
    /// over 128 arguments or 64 variables; values over 8192 bytes; invalid variable names;
    /// NUL-containing values, or more than 64 KiB of arguments and environment.
    pub fn new(
        executable: PathBuf,
        arguments: Vec<String>,
        directory: PathBuf,
        environment: BTreeMap<String, SecretString>,
    ) -> Result<Self, McpError> {
        for path in [&executable, &directory] {
            if !path.is_absolute()
                || path
                    .to_str()
                    .is_none_or(|text| text.len() > 4096 || text.contains('\0'))
            {
                return Err(McpError::Configuration);
            }
        }
        if arguments.len() > 128 || environment.len() > 64 {
            return Err(McpError::Configuration);
        }
        let mut bytes = 0usize;
        for value in &arguments {
            validate_value(value)?;
            bytes += value.len();
        }
        for (name, value) in &environment {
            if name.is_empty()
                || name.len() > 128
                || !name.bytes().enumerate().all(|(index, byte)| {
                    byte.is_ascii_alphabetic() || byte == b'_' || index > 0 && byte.is_ascii_digit()
                })
            {
                return Err(McpError::Configuration);
            }
            validate_value(value.expose_secret())?;
            bytes += name.len() + value.expose_secret().len();
        }
        if bytes > 64 * 1024 {
            return Err(McpError::Configuration);
        }
        Ok(Self {
            executable,
            arguments,
            directory,
            environment,
        })
    }
}

impl std::fmt::Debug for StdioGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("StdioGrant").finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(super) struct Registry {
    owners: tokio::sync::Mutex<Vec<Owner>>,
}

struct Owner {
    name: String,
    identity: u64,
    client: Arc<Client>,
    task: Option<JoinHandle<Result<(), McpError>>>,
}

pub(super) struct Client {
    outgoing: mpsc::Sender<Outbound>,
    pending: Mutex<BTreeMap<u64, oneshot::Sender<Result<Value, McpError>>>>,
    admission: Semaphore,
    failure: Mutex<Option<Failure>>,
    cancellation: CancellationToken,
    settled: watch::Receiver<bool>,
}

struct Outbound {
    bytes: Vec<u8>,
    written: Option<oneshot::Sender<Result<Value, McpError>>>,
}

#[derive(Clone, Copy)]
enum Failure {
    Closed,
    Protocol,
    Limit,
    Spawn,
}

/// Dropping an unfinished exchange stops this connection, including concurrent
/// exchanges. Keeping it open would leave unbounded abandoned remote work.
pub(super) struct StopOnDrop(pub Option<Arc<Client>>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(client) = &self.0 {
            client.cancellation.cancel();
        }
    }
}

impl Registry {
    pub(super) async fn settle(&self, name: &str, identity: u64) -> Result<(), McpError> {
        let deadline = Instant::now() + CLEANUP;
        let clients: Vec<_> = {
            let owners = tokio::time::timeout_at(deadline, self.owners.lock())
                .await
                .map_err(|_| McpError::Cleanup)?;
            owners
                .iter()
                .filter(|owner| owner.name == name && owner.identity <= identity)
                .map(|owner| owner.client.clone())
                .collect()
        };
        for client in &clients {
            client.cancellation.cancel();
        }
        for client in clients {
            tokio::time::timeout_at(deadline, client.shutdown())
                .await
                .map_err(|_| McpError::Cleanup)??;
        }
        Ok(())
    }

    pub(super) fn start(
        &self,
        name: &str,
        identity: u64,
        grant: &StdioGrant,
        cancellation: CancellationToken,
    ) -> Result<Arc<Client>, McpError> {
        let mut owners = self.owners.try_lock().map_err(|_| McpError::Unavailable)?;
        owners.retain(|owner| {
            !*owner.client.settled.borrow()
                || owner.task.as_ref().is_some_and(|task| !task.is_finished())
        });
        if owners
            .iter()
            .any(|owner| owner.name == name && !*owner.client.settled.borrow())
        {
            return Err(McpError::Cleanup);
        }
        if owners.len() >= 16 {
            return Err(McpError::Pending);
        }
        let (outgoing, receiver) = mpsc::channel(PENDING);
        let (settled, settlement) = watch::channel(false);
        let client = Arc::new(Client {
            outgoing,
            pending: Mutex::new(BTreeMap::new()),
            admission: Semaphore::new(PENDING),
            failure: Mutex::new(None),
            cancellation,
            settled: settlement,
        });
        let task = tokio::spawn(supervise(grant.clone(), client.clone(), receiver, settled));
        owners.push(Owner {
            name: name.into(),
            identity,
            client: client.clone(),
            task: Some(task),
        });
        Ok(client)
    }

    pub(super) async fn shutdown(&self, deadline: Instant) -> Result<(), McpError> {
        let mut owners = tokio::time::timeout_at(deadline, self.owners.lock())
            .await
            .map_err(|_| McpError::Cleanup)?;
        for owner in owners.iter() {
            owner.client.cancellation.cancel();
        }
        let mut failed = false;
        for owner in owners.iter_mut() {
            if let Some(task) = &mut owner.task {
                match tokio::time::timeout_at(deadline, task).await {
                    Ok(result) => {
                        owner.task = None;
                        if !matches!(result, Ok(Ok(()))) {
                            failed = true;
                        }
                    }
                    Err(_) => failed = true,
                }
            }
            failed |= !*owner.client.settled.borrow();
        }
        owners.retain(|owner| owner.task.is_some() || !*owner.client.settled.borrow());
        if failed {
            Err(McpError::Cleanup)
        } else {
            Ok(())
        }
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        for owner in self.owners.get_mut() {
            owner.client.cancellation.cancel();
        }
    }
}

impl Client {
    pub(super) fn available(&self) -> bool {
        !self.cancellation.is_cancelled()
    }

    pub(super) async fn shutdown(&self) -> Result<(), McpError> {
        self.cancellation.cancel();
        let mut settled = self.settled.clone();
        tokio::time::timeout(CLEANUP, settled.wait_for(|settled| *settled))
            .await
            .map_err(|_| McpError::Cleanup)?
            .map_err(|_| McpError::Cleanup)?;
        Ok(())
    }

    pub(super) async fn request(self: &Arc<Self>, body: &Value) -> Result<Value, McpError> {
        let _permit = self
            .admission
            .try_acquire()
            .map_err(|_| McpError::Pending)?;
        if !self.available() {
            return Err(self.error());
        }
        let bytes = encode(body)?;
        let (sender, receiver) = oneshot::channel();
        let id = body.get("id").and_then(Value::as_u64);
        let written = if let Some(id) = id {
            self.pending
                .lock()
                .map_err(|_| McpError::Unavailable)?
                .insert(id, sender);
            None
        } else {
            Some(sender)
        };
        let mut stop = StopOnDrop(Some(self.clone()));
        let result = async {
            self.outgoing
                .try_send(Outbound { bytes, written })
                .map_err(|_| McpError::Pending)?;
            tokio::select! {
                biased;
                result = receiver => result.unwrap_or_else(|_| Err(self.error())),
                () = self.cancellation.cancelled() => Err(self.error()),
            }
        }
        .await;
        if let Some(id) = id {
            self.pending
                .lock()
                .map_err(|_| McpError::Unavailable)?
                .remove(&id);
        }
        // A received response, including a JSON-RPC error, settles this exchange.
        // Dropping the future before here instead closes the transport.
        stop.0.take();
        result
    }

    fn error(&self) -> McpError {
        match self.failure.lock().ok().and_then(|failure| *failure) {
            Some(Failure::Protocol) => McpError::Protocol,
            Some(Failure::Limit) => McpError::Limit,
            Some(Failure::Spawn) => McpError::Spawn,
            _ => McpError::Stdio,
        }
    }
}

async fn supervise(
    grant: StdioGrant,
    client: Arc<Client>,
    receiver: mpsc::Receiver<Outbound>,
    settled: watch::Sender<bool>,
) -> Result<(), McpError> {
    // Guard startup belongs to the registered owner, including shutdown races.
    let mut guard = match ProcessGuard::start().await {
        Ok(guard) => guard,
        Err(_) => {
            client.cancellation.cancel();
            return Err(McpError::Cleanup);
        }
    };
    let child = if client.cancellation.is_cancelled() {
        Err(io::Error::other("connection cancelled before spawn"))
    } else {
        Command::new(&grant.executable)
            .args(&grant.arguments)
            .current_dir(&grant.directory)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .envs(
                grant
                    .environment
                    .iter()
                    .map(|(name, value)| (name, value.expose_secret())),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(
                guard
                    .as_ref()
                    .map_or(0, |guard| guard.group().as_raw_nonzero().get()),
            )
            .kill_on_drop(true)
            .spawn()
    };
    let mut child = match child {
        Ok(child) => child,
        Err(_) => {
            if !client.cancellation.is_cancelled()
                && let Ok(mut failure) = client.failure.lock()
            {
                *failure = Some(Failure::Spawn);
            }
            client.cancellation.cancel();
            if let Some(guard) = &mut guard {
                kill_process_group(guard.group(), Signal::KILL).map_err(|_| McpError::Cleanup)?;
                guard.reap().await.map_err(|_| McpError::Cleanup)?;
            }
            settled.send_replace(true);
            return Ok(());
        }
    };
    let process = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw);
    let result = async {
        let stdin = child.stdin.take().ok_or(Failure::Closed)?;
        let stdout = child.stdout.take().ok_or(Failure::Closed)?;
        let mut stderr = child.stderr.take().ok_or(Failure::Closed)?;
        let read = read(stdout, &client);
        let write = write(stdin, receiver);
        let discard = async {
            let mut buffer = [0u8; 4096];
            while stderr.read(&mut buffer).await.map_err(|_| Failure::Closed)? != 0 {}
            Ok::<_, Failure>(())
        };
        tokio::pin!(read, write, discard);
        let mut stderr_open = true;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            tokio::select! {
                biased;
                () = client.cancellation.cancelled() => return Err(Failure::Closed),
                result = &mut read => return result,
                result = &mut write => return result,
                result = &mut discard, if stderr_open => { result?; stderr_open = false; }
                _ = tick.tick() => {
                    if let Some(guard) = &guard
                        && guard.exited().map_err(|_| Failure::Closed)?
                    {
                        return Err(Failure::Closed);
                    }
                    let process = process.ok_or(Failure::Closed)?;
                    if waitid(WaitId::Pid(process), WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG)
                        .map_err(|_| Failure::Closed)?.is_some()
                    {
                        return Err(Failure::Closed);
                    }
                }
            }
        }
    }.await;
    if let Ok(mut failure) = client.failure.lock() {
        *failure = Some(result.err().unwrap_or(Failure::Closed));
    }
    client.cancellation.cancel();
    if let Ok(mut pending) = client.pending.lock() {
        pending.clear();
    }
    // WNOWAIT keeps the leader ID reserved until this final destructive signal.
    let group_id = guard.as_ref().map(ProcessGuard::group).or(process);
    let group = group_id.ok_or(McpError::Cleanup).and_then(|group| {
        match kill_process_group(group, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(rustix::io::Errno::PERM) if cfg!(target_os = "macos") => Ok(()),
            Err(_) => Err(McpError::Cleanup),
        }
    });
    let root = child.start_kill();
    child.wait().await.map_err(|_| McpError::Cleanup)?;
    if let Some(guard) = &mut guard {
        guard.reap().await.map_err(|_| McpError::Cleanup)?;
    }
    root.map_err(|_| McpError::Cleanup)?;
    group?;
    let process = group_id.ok_or(McpError::Cleanup)?;
    // Never repeat the signal after reaping: the ID could have been reused.
    loop {
        match test_kill_process_group(process) {
            Err(rustix::io::Errno::SRCH) => break,
            Ok(()) => {}
            Err(rustix::io::Errno::PERM) if cfg!(target_os = "macos") => {}
            Err(_) => return Err(McpError::Cleanup),
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    settled.send_replace(true);
    Ok(())
}

async fn read(stdout: ChildStdout, client: &Client) -> Result<(), Failure> {
    let mut reader = BufReader::with_capacity(4096, stdout);
    let mut frame = Vec::new();
    loop {
        let buffer = reader.fill_buf().await.map_err(|_| Failure::Closed)?;
        if buffer.is_empty() {
            return Err(Failure::Closed);
        }
        let length = buffer
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(buffer.len(), |index| index + 1);
        if frame.len() + length > RESPONSE_BYTES {
            return Err(Failure::Limit);
        }
        frame.extend_from_slice(&buffer[..length]);
        reader.consume(length);
        if frame.last() != Some(&b'\n') {
            continue;
        }
        let value: Value = serde_json::from_slice(&frame).map_err(|_| Failure::Protocol)?;
        frame.clear();
        if value["jsonrpc"] != "2.0" {
            return Err(Failure::Protocol);
        }
        if let Some(method) = value.get("method") {
            let method = method.as_str().ok_or(Failure::Protocol)?;
            if value.get("result").is_some() || value.get("error").is_some() {
                return Err(Failure::Protocol);
            }
            if let Some(id) = value.get("id") {
                if !(id.is_i64() || id.is_u64() || id.as_str().is_some_and(|id| id.len() <= 128)) {
                    return Err(Failure::Protocol);
                }
                let response = if method == "ping" {
                    json!({"jsonrpc":"2.0", "id":id, "result":{}})
                } else {
                    json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not supported"}})
                };
                client
                    .outgoing
                    .try_send(Outbound {
                        bytes: encode(&response).map_err(|_| Failure::Limit)?,
                        written: None,
                    })
                    .map_err(|_| Failure::Limit)?;
            }
            continue;
        }
        let id = value["id"].as_u64().ok_or(Failure::Protocol)?;
        let result = rpc_result(value, id);
        if matches!(result, Err(McpError::Protocol)) {
            return Err(Failure::Protocol);
        }
        let sender = client
            .pending
            .lock()
            .map_err(|_| Failure::Closed)?
            .remove(&id)
            .ok_or(Failure::Protocol)?;
        if sender.send(result).is_err() {
            return Err(Failure::Closed);
        }
    }
}

async fn write(
    mut stdin: ChildStdin,
    mut receiver: mpsc::Receiver<Outbound>,
) -> Result<(), Failure> {
    while let Some(outbound) = receiver.recv().await {
        stdin
            .write_all(&outbound.bytes)
            .await
            .map_err(|_| Failure::Closed)?;
        if let Some(written) = outbound.written
            && written.send(Ok(Value::Null)).is_err()
        {
            return Err(Failure::Closed);
        }
    }
    Err(Failure::Closed)
}

fn encode(value: &Value) -> Result<Vec<u8>, McpError> {
    struct Frame(Vec<u8>);
    impl io::Write for Frame {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0.len() + bytes.len() >= RESPONSE_BYTES {
                return Err(io::Error::other("MCP frame limit"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut frame = Frame(Vec::new());
    serde_json::to_writer(&mut frame, value).map_err(|_| McpError::Limit)?;
    frame.0.push(b'\n');
    Ok(frame.0)
}

fn validate_value(value: &str) -> Result<(), McpError> {
    if value.len() > 8192 || value.contains('\0') {
        Err(McpError::Configuration)
    } else {
        Ok(())
    }
}
