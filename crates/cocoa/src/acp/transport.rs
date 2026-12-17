//! Credit admission around the SDK's public frame channel, through physical flush.
//!
//! SDK queues are unbounded. Every admitted request owns a reply reservation until
//! stdout flushes, including SDK rejections and dropped responders. Application
//! updates reserve before enqueue. Only Cancel notifications enter the SDK; their
//! short handlers release ingress credits without waiting for output or Stop.
//! Malformed input and exhaustion close the connection, without another reply.
//! No client requests, dynamic handlers, proxies or SDK application tasks are used.

use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::v1::schema::{CancelNotification, SessionNotification};
use agent_client_protocol::{
    Channel, RawJsonRpcError, RawJsonRpcId, RawJsonRpcMessage, RawJsonRpcResponse, TransportFrame,
};
use futures_channel::mpsc;
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::pipe;
use tokio_util::sync::CancellationToken;

use super::Connection;

pub(super) const FRAME_BYTES: usize = 256 * 1024;
const INPUT_ENTRIES: usize = 32;
const INPUT_BYTES: usize = 1024 * 1024;
const OUTPUT_ENTRIES: usize = 256;
const OUTPUT_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct Gate {
    pub closed: CancellationToken,
    failed: AtomicBool,
    ledger: Mutex<Ledger>,
}

impl Gate {
    pub fn new() -> Self {
        Self {
            closed: CancellationToken::new(),
            failed: AtomicBool::new(false),
            ledger: Mutex::new(Ledger::default()),
        }
    }

    pub fn fail(&self) {
        self.failed.store(true, Ordering::Release);
        self.closed.cancel();
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub fn cleanup_failed(&self) {
        self.failed.store(true, Ordering::Release);
    }

    pub fn send_update(
        &self,
        connection: &Connection,
        update: SessionNotification,
    ) -> Result<(), agent_client_protocol::Error> {
        let enqueue = || -> Result<(), agent_client_protocol::Error> {
            if self.closed.is_cancelled() {
                return Err(agent_client_protocol::Error::internal_error());
            }
            let params = serde_json::to_value(&update)
                .map_err(|_| agent_client_protocol::Error::internal_error())?;
            let frame = TransportFrame::Single(RawJsonRpcMessage::notification(
                "session/update".into(),
                params,
            )?);
            let bytes = frame.to_json()?.len() + 1;
            let mut ledger = self
                .ledger
                .lock()
                .map_err(|_| agent_client_protocol::Error::internal_error())?;
            if bytes > FRAME_BYTES
                || bytes > OUTPUT_BYTES - ledger.output_bytes
                || ledger.requests.len() + ledger.updates.len() >= OUTPUT_ENTRIES
            {
                return Err(agent_client_protocol::Error::internal_error());
            }
            ledger.updates.push_back(bytes);
            ledger.output_bytes += bytes;
            // This and enqueue run without an await on the current-thread runtime,
            // preserving the reservation FIFO across all session producers.
            connection.send_notification(update)
        };
        let result = enqueue();
        if result.is_err() {
            self.fail();
        }
        result
    }

    pub fn cancel_dispatched(&self) -> Result<(), agent_client_protocol::Error> {
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| agent_client_protocol::Error::internal_error())?;
        let bytes = ledger
            .notifications
            .pop_front()
            .ok_or_else(agent_client_protocol::Error::internal_error)?;
        ledger.input_bytes -= bytes;
        Ok(())
    }

    fn admit(&self, frame: &TransportFrame, bytes: usize) -> io::Result<bool> {
        let mut ledger = self.ledger.lock().map_err(|_| failed())?;
        match frame {
            TransportFrame::Single(RawJsonRpcMessage::Request(request)) => {
                if request.method.len() > 256
                    || matches!(&request.id, RawJsonRpcId::Str(id) if id.len() > 256)
                    || ledger.requests.iter().any(|entry| entry.id == request.id)
                {
                    return Err(failed());
                }
                // SDK automatic errors can contain escaped input-derived details.
                // Bound them before ingress, not only after redacting at the writer.
                let reply = bytes * 8 + 8192;
                if ledger.requests.len() + ledger.updates.len() >= OUTPUT_ENTRIES
                    || reply > OUTPUT_BYTES - ledger.output_bytes
                {
                    return Err(failed());
                }
                ledger.check_input(bytes)?;
                ledger.requests.push(Request {
                    id: request.id.clone(),
                    input: bytes,
                    output: reply,
                });
                ledger.input_bytes += bytes;
                ledger.output_bytes += reply;
            }
            TransportFrame::Single(RawJsonRpcMessage::Notification(notification)) => {
                if notification.method.as_ref() != "session/cancel" {
                    return Ok(false);
                }
                let params = notification
                    .params
                    .clone()
                    .map(agent_client_protocol::RawJsonRpcParams::into_value)
                    .unwrap_or_default();
                serde_json::from_value::<CancelNotification>(params).map_err(|_| failed())?;
                ledger.check_input(bytes)?;
                ledger.notifications.push_back(bytes);
                ledger.input_bytes += bytes;
            }
            TransportFrame::Single(RawJsonRpcMessage::Response(_)) => return Ok(false),
            _ => return Err(failed()),
        }
        Ok(true)
    }

    fn allowance(&self, frame: &TransportFrame) -> io::Result<usize> {
        let ledger = self.ledger.lock().map_err(|_| failed())?;
        match frame {
            TransportFrame::Single(RawJsonRpcMessage::Response(response)) => ledger
                .requests
                .iter()
                .find(|entry| &entry.id == response.id())
                .map(|entry| entry.output)
                .ok_or_else(failed),
            TransportFrame::Single(RawJsonRpcMessage::Notification(notification))
                if notification.method.as_ref() == "session/update" =>
            {
                ledger.updates.front().copied().ok_or_else(failed)
            }
            _ => Err(failed()),
        }
    }

    fn written(&self, frame: &TransportFrame) -> io::Result<()> {
        let mut ledger = self.ledger.lock().map_err(|_| failed())?;
        match frame {
            TransportFrame::Single(RawJsonRpcMessage::Response(response)) => {
                let index = ledger
                    .requests
                    .iter()
                    .position(|entry| &entry.id == response.id())
                    .ok_or_else(failed)?;
                let entry = ledger.requests.swap_remove(index);
                ledger.input_bytes -= entry.input;
                ledger.output_bytes -= entry.output;
            }
            TransportFrame::Single(RawJsonRpcMessage::Notification(_)) => {
                let bytes = ledger.updates.pop_front().ok_or_else(failed)?;
                ledger.output_bytes -= bytes;
            }
            _ => return Err(failed()),
        }
        Ok(())
    }
}

pub(super) async fn exchange(
    gate: Arc<Gate>,
    channel: Channel,
    driver: impl Future<Output = Result<(), agent_client_protocol::Error>>,
) {
    let (receiver, sender) = channel.into_parts();
    let connection = async {
        tokio::try_join!(
            async { driver.await.map_err(|_| failed()) },
            read(&gate, sender),
            write(&gate, receiver),
        )?;
        Ok::<(), io::Error>(())
    };
    tokio::select! {
        biased;
        () = gate.closed.cancelled() => {}
        result = connection => if result.is_err() { gate.fail(); },
    }
    gate.closed.cancel();
}

#[derive(Default)]
struct Ledger {
    requests: Vec<Request>,
    notifications: VecDeque<usize>,
    updates: VecDeque<usize>,
    input_bytes: usize,
    output_bytes: usize,
}

impl Ledger {
    fn check_input(&self, bytes: usize) -> io::Result<()> {
        if self.requests.len() + self.notifications.len() >= INPUT_ENTRIES
            || bytes > INPUT_BYTES - self.input_bytes
        {
            return Err(failed());
        }
        Ok(())
    }
}

struct Request {
    id: RawJsonRpcId,
    input: usize,
    output: usize,
}

async fn read(gate: &Gate, sender: mpsc::UnboundedSender<TransportFrame>) -> io::Result<()> {
    let mut reader = BufReader::new(pipe::Receiver::from_owned_fd(rustix::io::dup(
        std::io::stdin(),
    )?)?);
    loop {
        let mut limited = reader.take(FRAME_BYTES as u64 + 1);
        let mut bytes = Vec::new();
        let count = limited.read_until(b'\n', &mut bytes).await?;
        reader = limited.into_inner();
        if count == 0 {
            gate.closed.cancel();
            return Ok(());
        }
        if count > FRAME_BYTES {
            return Err(failed());
        }
        let line = std::str::from_utf8(&bytes).map_err(|_| failed())?;
        let frame = TransportFrame::parse_json(line);
        if gate.admit(&frame, count)? {
            sender.unbounded_send(frame).map_err(|_| failed())?;
        }
        tokio::task::yield_now().await;
    }
}

async fn write(
    gate: &Gate,
    mut receiver: mpsc::UnboundedReceiver<TransportFrame>,
) -> io::Result<()> {
    let mut writer = pipe::Sender::from_owned_fd(rustix::io::dup(std::io::stdout())?)?;
    while let Some(mut frame) = receiver.next().await {
        let allowance = gate.allowance(&frame)?;
        if let TransportFrame::Single(RawJsonRpcMessage::Response(RawJsonRpcResponse::Error {
            error,
            ..
        })) = &mut frame
        {
            **error = RawJsonRpcError::new(
                error.code,
                match error.code {
                    -32000 => "Authentication required; configure Cocoa outside the editor",
                    -32602 => "Unsupported or invalid input",
                    -32600 => "Request invalid or session busy",
                    -32601 => "Method not supported",
                    _ => "Session failed; local cleanup may be unconfirmed",
                },
            );
        }
        let mut bytes = frame.to_json().map_err(|_| failed())?.into_bytes();
        bytes.push(b'\n');
        if bytes.len() > allowance {
            return Err(failed());
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            writer.write_all(&bytes).await?;
            writer.flush().await
        })
        .await
        .map_err(|_| failed())??;
        gate.written(&frame)?;
    }
    Ok(())
}

fn failed() -> io::Error {
    io::Error::other("ACP transport failed")
}
