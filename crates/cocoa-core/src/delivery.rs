//! Opt-in complete live delivery, independent of execution and canonical history.
//!
//! Attach one channel to one engine with [`crate::engine::Engine::with_delivery`].
//! Consumers supply the session/agent identity; invocation, model round, attempt,
//! cell and operation identities are local to that engine. There is no replay.
//!
//! Producers enqueue synchronously without waiting for consumers. The queue has
//! exact entry and byte budgets. Bytes count the event's inline size plus UTF-8
//! string lengths, not allocator overhead. One oversized event fails delivery.
//! Receiving an event releases its budget; downstream buffers need their own
//! bounds. No task, writer or unbounded staging queue sits behind this channel.
//!
//! Overflow and receiver loss latch the first failure out of band. After failure,
//! no more events are accepted and `recv` returns that failure instead of queued
//! data. An owner must watch [`DeliveryMonitor::failed`] even between turns, since
//! command observers can outlive a turn. Delivery failure does not cancel work or
//! change `RunOutput` or stored evidence. The owner must stop and settle its work
//! separately, while continuing to poll the engine. Slow delivery never blocks
//! cancellation. Closure alone, or a successful `RunOutput`, is not delivery success.
//!
//! Assistant deltas are provisional. `AssistantTextCompleted` is the full text,
//! not another delta. The caller must reconcile it with the concatenated prefix
//! for that model attempt: append only a matching missing suffix, or report a
//! divergent prefix as delivery failure. Completion-only providers have an empty
//! prefix. Never append `AnswerCompleted` or `RunOutput.answer` again. A failed
//! attempt invalidates its provisional text; a retry has a new identity and does
//! not retract earlier output. Append-only protocols must expose failure rather
//! than silently joining attempts. Complete text is still provisional until the
//! attempt finishes successfully. Invocation completion follows the foreground
//! run result. A cancelled outcome confirms cancellation settlement; a failed
//! outcome can include unconfirmed cleanup. Neither invocation completion nor
//! channel closure means accepted background commands have finished.
//! A tool-response provider must call `ObservationSink::assistant_text_completed`,
//! even for empty text. Omitting this boundary fails delivery explicitly rather
//! than making completion-only tool commentary disappear.
//!
//! Observation payloads bypass UI truncation but remain presentation metadata,
//! not execution evidence. A host's `ActivityOutput.truncated` still describes a
//! bounded command/diff preview. Opaque provider continuation data is never sent.

use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch};

use crate::{engine::EventKind, store::InvocationId};

/// One request attempt within an invocation. Both counters start at zero.
/// Retries advance `attempt`, not `round`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelAttempt {
    pub round: u32,
    pub attempt: u32,
}

/// One ordered notification. Capability observers retain their invocation even
/// when later invocations have started; their operation IDs are invocation-local.
#[derive(Clone, Debug, PartialEq)]
pub struct DeliveryEvent {
    pub invocation: InvocationId,
    /// Present on model notifications, absent on invocation/cell/capability events.
    pub model: Option<ModelAttempt>,
    pub kind: DeliveryEventKind,
}

/// Complete delivery adds terminal boundaries without changing UI event types.
#[derive(Clone, Debug, PartialEq)]
pub enum DeliveryEventKind {
    Observation(EventKind),
    ModelAttemptStarted,
    ModelAttemptFinished {
        outcome: DeliveryOutcome,
    },
    /// Authoritative text for this attempt, including text before tool execution.
    /// Reconcile with its deltas; do not append this entire string after them.
    AssistantTextCompleted {
        text: String,
    },
    /// Marks the foreground run returning. Successful completion follows its
    /// foreground notifications; failed cleanup can produce more settlement
    /// events during shutdown. Late command updates may follow any outcome.
    /// Success requires a completed outcome, successful text reconciliation, and
    /// no delivery failure, not merely an engine result or channel closure.
    InvocationFinished {
        outcome: DeliveryOutcome,
    },
}

/// Sanitized lifecycle outcome; detailed execution errors stay with the run result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// Sticky delivery failure. No partial stream can recover within this channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    #[error("complete event entry budget exhausted")]
    EntriesExceeded,
    #[error("complete event byte budget exhausted")]
    BytesExceeded,
    #[error("complete event receiver dropped")]
    ReceiverClosed,
    #[error("complete event publishers closed")]
    PublisherClosed,
    #[error("model attempt identity exhausted")]
    IdentityExhausted,
    #[error("provider omitted complete tool-response text")]
    MissingTextCompletion,
}

/// Invalid channel bounds, rejected before allocation.
#[derive(Debug, thiserror::Error)]
#[error("complete event budgets must be positive and representable")]
pub struct DeliverySettingsError;

/// Engine-lifetime delivery endpoint. Clones keep the channel open, including
/// clones retained by capability observers. Use a separate channel per engine.
#[derive(Clone, Debug)]
pub struct DeliveryPublisher {
    sender: mpsc::Sender<QueuedEvent>,
    state: Arc<Mutex<DeliveryState>>,
    bytes: usize,
}

impl DeliveryPublisher {
    /// Create a single-consumer channel with entry and aggregate byte bounds.
    ///
    /// # Errors
    /// Reject zero bounds or an entry count above Tokio's semaphore limit.
    pub fn channel(
        entries: usize,
        bytes: usize,
    ) -> Result<(Self, DeliveryReceiver), DeliverySettingsError> {
        if entries == 0 || entries > tokio::sync::Semaphore::MAX_PERMITS || bytes == 0 {
            return Err(DeliverySettingsError);
        }
        let (sender, receiver) = mpsc::channel(entries);
        let (failure, _) = watch::channel(None);
        let state = Arc::new(Mutex::new(DeliveryState {
            queued_bytes: 0,
            failure,
        }));
        Ok((
            Self {
                sender,
                state: state.clone(),
                bytes,
            },
            DeliveryReceiver { receiver, state },
        ))
    }

    /// An independent failure signal that does not keep event producers alive.
    #[must_use]
    pub fn monitor(&self) -> DeliveryMonitor {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        DeliveryMonitor {
            failure: state.failure.subscribe(),
        }
    }

    pub(crate) fn fail(&self, error: DeliveryError) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fail(error);
    }

    pub(crate) fn publish(
        &self,
        invocation: InvocationId,
        model: Option<ModelAttempt>,
        kind: DeliveryEventKind,
    ) {
        let bytes = match &kind {
            DeliveryEventKind::Observation(event) => event_text_bytes(event),
            DeliveryEventKind::AssistantTextCompleted { text } => text.len(),
            _ => 0,
        };
        self.publish_with(invocation, model, bytes, || kind);
    }

    pub(crate) fn publish_with(
        &self,
        invocation: InvocationId,
        model: Option<ModelAttempt>,
        text_bytes: usize,
        kind: impl FnOnce() -> DeliveryEventKind,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.failure.borrow().is_some() {
            return;
        }
        let bytes = size_of::<DeliveryEvent>().saturating_add(text_bytes);
        if bytes > self.bytes.saturating_sub(state.queued_bytes) {
            state.fail(DeliveryError::BytesExceeded);
            return;
        }
        match self.sender.try_reserve() {
            Ok(permit) => {
                state.queued_bytes += bytes;
                permit.send(QueuedEvent {
                    event: DeliveryEvent {
                        invocation,
                        model,
                        kind: kind(),
                    },
                    bytes,
                });
            }
            Err(mpsc::error::TrySendError::Full(_)) => state.fail(DeliveryError::EntriesExceeded),
            Err(mpsc::error::TrySendError::Closed(_)) => state.fail(DeliveryError::ReceiverClosed),
        }
    }
}

/// A single consumer. Dropping it reports receiver loss unless all publishers
/// have closed and the queue is drained, even when no producer is currently
/// publishing. There is no resubscription after loss.
pub struct DeliveryReceiver {
    receiver: mpsc::Receiver<QueuedEvent>,
    state: Arc<Mutex<DeliveryState>>,
}

impl DeliveryReceiver {
    /// Drain an already published event without waiting. `None` means the queue
    /// is currently empty, not that an invocation or its background work settled.
    /// Check after joining producers to order their final events before a reply.
    ///
    /// # Errors
    /// Return the sticky delivery failure before queued data, or publisher closure
    /// once the queue is drained, matching [`Self::recv`].
    pub fn try_recv(&mut self) -> Result<Option<DeliveryEvent>, DeliveryError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(error) = *state.failure.borrow() {
            return Err(error);
        }
        match self.receiver.try_recv() {
            Ok(queued) => {
                state.queued_bytes -= queued.bytes;
                Ok(Some(queued.event))
            }
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => Err(DeliveryError::PublisherClosed),
        }
    }

    /// Receive the next event in enqueue order, releasing its queue budget.
    /// This future is cancellation safe.
    ///
    /// # Errors
    /// Return the latched failure before any remaining queued events, or explicit
    /// publisher closure after the queue drains. Neither is a success marker.
    pub async fn recv(&mut self) -> Result<DeliveryEvent, DeliveryError> {
        let mut monitor = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            DeliveryMonitor {
                failure: state.failure.subscribe(),
            }
        };
        tokio::select! {
            biased;
            error = monitor.failed() => Err(error),
            queued = self.receiver.recv() => {
                let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(queued) = &queued {
                    state.queued_bytes -= queued.bytes;
                }
                if let Some(error) = *state.failure.borrow() {
                    return Err(error);
                }
                queued.map(|queued| queued.event).ok_or(DeliveryError::PublisherClosed)
            }
        }
    }
}

impl Drop for DeliveryReceiver {
    fn drop(&mut self) {
        if !self.receiver.is_closed() || !self.receiver.is_empty() {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.fail(DeliveryError::ReceiverClosed);
        }
    }
}

/// Out-of-band failure notification, independent of queue capacity and draining.
#[derive(Clone, Debug)]
pub struct DeliveryMonitor {
    failure: watch::Receiver<Option<DeliveryError>>,
}

impl DeliveryMonitor {
    /// The first failure, if any. A healthy channel does not establish execution
    /// success or acknowledge delivery to a downstream transport.
    #[must_use]
    pub fn failure(&self) -> Option<DeliveryError> {
        *self.failure.borrow()
    }

    /// Wait for failure without consuming events. Cancelling this wait is safe.
    /// Publisher closure is returned if both endpoints disappear without failure.
    pub async fn failed(&mut self) -> DeliveryError {
        loop {
            if let Some(error) = *self.failure.borrow_and_update() {
                return error;
            }
            if self.failure.changed().await.is_err() {
                return DeliveryError::PublisherClosed;
            }
        }
    }
}

#[derive(Debug)]
struct QueuedEvent {
    event: DeliveryEvent,
    bytes: usize,
}

#[derive(Debug)]
struct DeliveryState {
    queued_bytes: usize,
    failure: watch::Sender<Option<DeliveryError>>,
}

impl DeliveryState {
    fn fail(&mut self, error: DeliveryError) {
        if self.failure.borrow().is_none() {
            self.failure.send_replace(Some(error));
        }
    }
}

pub(crate) fn event_text_bytes(event: &EventKind) -> usize {
    match event {
        EventKind::ReasoningText { text, .. }
        | EventKind::CellStarted { text, .. }
        | EventKind::CellFinished { text, .. }
        | EventKind::AssistantText { text, .. }
        | EventKind::AnswerCompleted { text, .. }
        | EventKind::Printed { text, .. } => text.len(),
        EventKind::CapabilityStarted { name, .. } => name.len(),
        EventKind::CapabilityInput { title, text, .. } => title.len().saturating_add(text.len()),
        EventKind::CapabilityOutput { output, .. } => output.text.len(),
        EventKind::ModelStarted { .. }
        | EventKind::SteeringApplied
        | EventKind::ProviderRetryScheduled { .. }
        | EventKind::ProviderRetryStarted
        | EventKind::ModelFinished { .. }
        | EventKind::ReasoningStarted { .. }
        | EventKind::ReasoningFinished { .. }
        | EventKind::ExecutionState { .. }
        | EventKind::CapabilityFinished { .. } => 0,
    }
}
