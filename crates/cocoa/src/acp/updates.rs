//! Complete engine observations translated to append-only ACP text and tool cards.

use agent_client_protocol::{
    Error,
    v1::schema::{
        ContentChunk, SessionId, SessionNotification, SessionUpdate, ToolCall, ToolCallStatus,
        ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    },
};
use cocoa::session::AgentDelivery;
use cocoa_core::{
    delivery::{DeliveryError, DeliveryEvent, DeliveryEventKind, DeliveryOutcome, ModelAttempt},
    engine::{ActivityStatus, EventKind},
    store::{AgentId, InvocationId},
};
use std::sync::Arc;
use tokio::sync::mpsc;

use super::{Connection, transport::Gate};

pub(super) struct Deliveries {
    incoming: mpsc::Receiver<AgentDelivery>,
    engines: Vec<EngineDelivery>,
    root: AgentId,
    session: SessionId,
    connection: Connection,
    gate: Arc<Gate>,
}

impl Deliveries {
    pub fn new(
        incoming: mpsc::Receiver<AgentDelivery>,
        root: AgentId,
        session: SessionId,
        connection: Connection,
        gate: Arc<Gate>,
    ) -> Self {
        Self {
            incoming,
            engines: Vec::with_capacity(33),
            root,
            session,
            connection,
            gate,
        }
    }

    pub fn drain(&mut self, stopping: bool) -> Result<(), Error> {
        while let Ok(delivery) = self.incoming.try_recv() {
            if self.engines.len() >= 33
                || self
                    .engines
                    .iter()
                    .any(|engine| engine.delivery.agent == delivery.agent)
            {
                return Err(Error::internal_error());
            }
            self.engines.push(EngineDelivery {
                delivery,
                attempt: None,
                active: false,
                closed: false,
                cell: None,
                printed: String::new(),
            });
        }
        for engine in &mut self.engines {
            if engine.delivery.monitor.failure().is_some() {
                return Err(Error::internal_error());
            }
            if engine.closed {
                continue;
            }
            // Producers and this adapter share a current-thread runtime. With no
            // await here, joining a run/Stop then draining observes every event
            // published before that completion, without a timing-based barrier.
            for _ in 0..super::DELIVERY_ENTRIES {
                match engine.delivery.receiver.try_recv() {
                    Ok(Some(event)) => {
                        for update in engine.translate(event, self.root, stopping)? {
                            self.gate.send_update(
                                &self.connection,
                                SessionNotification::new(self.session.clone(), update),
                            )?;
                        }
                    }
                    Ok(None) => break,
                    Err(DeliveryError::PublisherClosed) if !engine.active => {
                        engine.closed = true;
                        break;
                    }
                    Err(_) => return Err(Error::internal_error()),
                }
            }
        }
        Ok(())
    }

    pub fn failed_notice(&self) {
        let update = SessionUpdate::AgentMessageChunk(ContentChunk::new("\nCocoa could not deliver a complete result. This session is closed; saved history and completed effects remain.\n".into()));
        if self
            .gate
            .send_update(
                &self.connection,
                SessionNotification::new(self.session.clone(), update),
            )
            .is_err()
        {
            self.gate.fail();
        }
    }
}

struct EngineDelivery {
    delivery: AgentDelivery,
    attempt: Option<Attempt>,
    active: bool,
    closed: bool,
    cell: Option<usize>,
    printed: String,
}

struct Attempt {
    invocation: InvocationId,
    model: ModelAttempt,
    text: String,
    complete: bool,
    parts: usize,
}

impl EngineDelivery {
    fn translate(
        &mut self,
        event: DeliveryEvent,
        root: AgentId,
        stopping: bool,
    ) -> Result<Vec<SessionUpdate>, Error> {
        let mut updates = Vec::new();
        let agent = i64::from(self.delivery.agent);
        let invocation = event.invocation;
        let prefix = format!("agent/{agent}/turn/{}", invocation.0);
        let child = self.delivery.agent != root;
        match event.kind {
            DeliveryEventKind::ModelAttemptStarted => {
                self.active = true;
                let model = event.model.ok_or_else(Error::internal_error)?;
                self.attempt = Some(Attempt {
                    invocation,
                    model,
                    text: String::new(),
                    complete: false,
                    parts: 0,
                });
                if child {
                    updates.push(SessionUpdate::ToolCall(
                        ToolCall::new(model_id(&prefix, model), format!("Child agent {agent}"))
                            .status(ToolCallStatus::InProgress),
                    ));
                }
            }
            DeliveryEventKind::AssistantTextCompleted { text } => {
                let attempt = self.attempt_mut(invocation, event.model)?;
                if !text.starts_with(&attempt.text) || text.len() > super::DELIVERY_BYTES {
                    return Err(Error::internal_error());
                }
                if child {
                    if attempt.complete {
                        return Err(Error::internal_error());
                    }
                    let id = model_id(&prefix, attempt.model);
                    for (index, part) in chunks(&text).into_iter().enumerate() {
                        updates.push(SessionUpdate::ToolCall(
                            ToolCall::new(
                                format!("{id}/text/{index}"),
                                format!("Child agent {agent} output"),
                            )
                            .status(ToolCallStatus::InProgress)
                            .content(vec![part.into()]),
                        ));
                        attempt.parts += 1;
                    }
                } else {
                    append_text(&mut updates, &text[attempt.text.len()..]);
                }
                attempt.text = text;
                attempt.complete = true;
            }
            DeliveryEventKind::ModelAttemptFinished { outcome } => {
                let attempt = self.attempt_mut(invocation, event.model)?;
                if outcome == DeliveryOutcome::Completed && !attempt.complete {
                    return Err(Error::internal_error());
                }
                // A cancelled turn is visibly partial. An automatic retry cannot
                // retract its failed prefix, so it must fail this session instead.
                if outcome != DeliveryOutcome::Completed && !attempt.text.is_empty() && !stopping {
                    return Err(Error::internal_error());
                }
                if child {
                    let status = if outcome == DeliveryOutcome::Completed {
                        ToolCallStatus::Completed
                    } else {
                        ToolCallStatus::Failed
                    };
                    let id = model_id(&prefix, attempt.model);
                    for part in 0..attempt.parts {
                        updates.push(tool_update(
                            format!("{id}/text/{part}"),
                            ToolCallUpdateFields::new().status(status),
                        ));
                    }
                    updates.push(tool_update(
                        model_id(&prefix, attempt.model),
                        ToolCallUpdateFields::new().status(
                            if outcome == DeliveryOutcome::Completed {
                                ToolCallStatus::Completed
                            } else {
                                ToolCallStatus::Failed
                            },
                        ),
                    ));
                }
            }
            DeliveryEventKind::InvocationFinished { .. } => {
                self.active = false;
                self.attempt = None;
                self.cell = None;
                self.printed.clear();
            }
            DeliveryEventKind::Observation(observation) => match observation {
                EventKind::AssistantText { text, .. } => {
                    let attempt = self.attempt_mut(invocation, event.model)?;
                    if attempt.complete || text.len() > super::DELIVERY_BYTES - attempt.text.len() {
                        return Err(Error::internal_error());
                    }
                    attempt.text.push_str(&text);
                    if !child {
                        append_text(&mut updates, &text);
                    }
                }
                EventKind::ReasoningText { text, .. } if !child => {
                    for text in chunks(&text) {
                        updates.push(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            text.into(),
                        )));
                    }
                }
                EventKind::CapabilityStarted {
                    operation, name, ..
                } => {
                    let title = if child {
                        format!("Child {agent}: {name}")
                    } else {
                        name.clone()
                    };
                    updates.push(SessionUpdate::ToolCall(
                        ToolCall::new(format!("{prefix}/operation/{}", operation.0), title)
                            .kind(kind(&name))
                            .status(ToolCallStatus::InProgress),
                    ));
                }
                EventKind::CapabilityInput {
                    operation,
                    title,
                    text,
                    ..
                } => {
                    let title = if child {
                        format!("Child {agent}: {title}")
                    } else {
                        title
                    };
                    updates.push(tool_update(
                        format!("{prefix}/operation/{}", operation.0),
                        ToolCallUpdateFields::new()
                            .title(title)
                            .content(vec![text.into()]),
                    ));
                }
                EventKind::CapabilityOutput { operation, output } => {
                    let label = match output.kind {
                        cocoa_core::capability::ActivityOutputKind::Diff => "Diff preview",
                        cocoa_core::capability::ActivityOutputKind::Command => "Command output",
                    };
                    let suffix = if output.truncated {
                        "\n[Preview truncated; full retained output remains in Cocoa.]"
                    } else {
                        ""
                    };
                    updates.push(tool_update(
                        format!("{prefix}/operation/{}", operation.0),
                        ToolCallUpdateFields::new()
                            .content(vec![format!("{label}\n{}{suffix}", output.text).into()]),
                    ));
                }
                EventKind::CapabilityFinished { operation, status } => updates.push(tool_update(
                    format!("{prefix}/operation/{}", operation.0),
                    ToolCallUpdateFields::new().status(status_of(status)),
                )),
                EventKind::CellStarted { cell, text, .. } => {
                    self.cell = Some(cell);
                    self.printed.clear();
                    let title = if child {
                        format!("Child {agent}: JavaScript cell")
                    } else {
                        "JavaScript cell".into()
                    };
                    updates.push(SessionUpdate::ToolCall(
                        ToolCall::new(format!("{prefix}/cell/{cell}"), title)
                            .kind(ToolKind::Execute)
                            .status(ToolCallStatus::InProgress)
                            .content(vec![text.into()]),
                    ));
                }
                EventKind::Printed { text, .. } => {
                    if let Some(cell) = self.cell {
                        if text.len() > super::DELIVERY_BYTES - self.printed.len() {
                            return Err(Error::internal_error());
                        }
                        self.printed.push_str(&text);
                        updates.push(tool_update(
                            format!("{prefix}/cell/{cell}"),
                            ToolCallUpdateFields::new().content(vec![self.printed.clone().into()]),
                        ));
                    }
                }
                EventKind::CellFinished {
                    cell, status, text, ..
                } => {
                    updates.push(tool_update(
                        format!("{prefix}/cell/{cell}"),
                        ToolCallUpdateFields::new()
                            .status(status_of(status))
                            .content(vec![text.into()]),
                    ));
                    self.cell = None;
                    self.printed.clear();
                }
                // AnswerCompleted is a TUI snapshot, not another appendable answer.
                _ => {}
            },
        }
        Ok(updates)
    }

    fn attempt_mut(
        &mut self,
        invocation: InvocationId,
        model: Option<ModelAttempt>,
    ) -> Result<&mut Attempt, Error> {
        self.attempt
            .as_mut()
            .filter(|attempt| attempt.invocation == invocation && Some(attempt.model) == model)
            .ok_or_else(Error::internal_error)
    }
}

fn append_text(updates: &mut Vec<SessionUpdate>, text: &str) {
    for text in chunks(text) {
        updates.push(SessionUpdate::AgentMessageChunk(ContentChunk::new(
            text.into(),
        )));
    }
}

fn chunks(mut text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    while !text.is_empty() {
        let mut end = text.len().min(16 * 1024);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(&text[..end]);
        text = &text[end..];
    }
    chunks
}

fn tool_update(id: String, fields: ToolCallUpdateFields) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id, fields))
}
fn model_id(prefix: &str, model: ModelAttempt) -> String {
    format!("{prefix}/model/{}/{}", model.round, model.attempt)
}
fn status_of(status: ActivityStatus) -> ToolCallStatus {
    match status {
        ActivityStatus::Running | ActivityStatus::Deferred => ToolCallStatus::InProgress,
        ActivityStatus::Completed => ToolCallStatus::Completed,
        _ => ToolCallStatus::Failed,
    }
}
fn kind(name: &str) -> ToolKind {
    match name {
        "cocoa.read" => ToolKind::Read,
        "cocoa.write" | "cocoa.edit" => ToolKind::Edit,
        "cocoa.run" => ToolKind::Execute,
        "cocoa.search" | "cocoa.find" => ToolKind::Search,
        _ => ToolKind::Other,
    }
}
