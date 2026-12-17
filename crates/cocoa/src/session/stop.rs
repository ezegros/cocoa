//! Reusable session ownership, independent of any frontend protocol.

use std::{
    sync::{Arc, Mutex as BlockingMutex},
    time::Duration,
};

use cocoa_core::engine::{RunError, RunOutput, RunRequest};
use tokio::{
    sync::{Mutex, oneshot, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::{CommandError, Session};
use crate::{agent_factory::LocalAgentFactory, agents::AgentManager, mcp::McpManager};
use cocoa_tools::ProjectEnvironment;

/// One foreground invocation at a time, with separately reachable session-wide Stop.
/// Admitted invocations run in owned tasks even if the caller drops its wait.
/// Stop never drops or aborts `Engine::run`. Keep the Tokio runtime alive through
/// consuming `close`; dropping this owner starts cleanup but cannot confirm it.
pub struct ReusableSession {
    session: Option<Arc<Mutex<Option<Session>>>>,
    control: StopControl,
}

/// Cloneable control for this session only. Completion means owned local work
/// settled, not that remote HTTP effects or escaped descendants were undone.
#[derive(Clone)]
pub struct StopControl {
    shared: Arc<Control>,
}

/// Admission and cleanup failures, without frontend-specific stop reasons.
#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
pub enum StopError {
    #[error("session already has active work or is stopping")]
    Busy,
    #[error("session reuse is faulted; consuming close is required")]
    Faulted,
    #[error("session is closed")]
    Closed,
    #[error("session stop could not confirm settlement and safe reuse")]
    Unsettled,
}

/// Preserve the engine's exact result, including runtime-preserved/reset cancellation.
#[derive(Debug, thiserror::Error)]
pub enum SessionRunError {
    #[error(transparent)]
    Admission(#[from] StopError),
    #[error(transparent)]
    Run(#[from] RunError),
}

impl ReusableSession {
    pub(super) fn new(session: Session) -> Self {
        let control = StopControl {
            shared: Arc::new(Control {
                state: BlockingMutex::new(State::Ready),
                agents: session.agents.clone(),
                factory: session.factory.clone(),
                environment: session.environment.clone(),
                mcp: session.mcp.clone(),
                timeout: session.stop_timeout,
            }),
        };
        Self {
            session: Some(Arc::new(Mutex::new(Some(session)))),
            control,
        }
    }

    /// Obtain control before borrowing the session for foreground execution.
    #[must_use]
    pub fn stop_control(&self) -> StopControl {
        self.control.clone()
    }

    /// Admit one prompt immediately, without a queue. Dropping the caller's wait
    /// does not abandon its engine; use Stop to cancel it. Committed success is
    /// returned unchanged even when Stop races its completion.
    ///
    /// # Errors
    /// Reject overlap, stopping, faulted or closed sessions. Preserve engine errors.
    pub async fn run(&self, request: RunRequest) -> Result<RunOutput, SessionRunError> {
        let session = self.session.as_ref().ok_or(StopError::Closed)?.clone();
        let cancellation = CancellationToken::new();
        let (settled, completion) = watch::channel(None);
        {
            let mut state = self
                .control
                .shared
                .state
                .lock()
                .map_err(|_| StopError::Faulted)?;
            match &*state {
                State::Ready => {}
                State::Running { .. } => return Err(StopError::Busy.into()),
                State::Stopping { result } => {
                    return Err(if result.borrow().is_some() {
                        StopError::Faulted
                    } else {
                        StopError::Busy
                    }
                    .into());
                }
                State::Faulted => return Err(StopError::Faulted.into()),
                State::Closing | State::Closed => return Err(StopError::Closed.into()),
            }
            *state = State::Running {
                cancellation: cancellation.clone(),
                completion,
            };
        }
        let (sender, receiver) = oneshot::channel();
        let control = self.control.clone();
        tokio::spawn(async move {
            let mut owned = session.lock().await;
            let result = match owned.as_mut() {
                Some(session) => session
                    .engine
                    .run(request, cancellation)
                    .await
                    .map_err(SessionRunError::Run),
                None => Err(StopError::Closed.into()),
            };
            let reusable = matches!(
                &result,
                Ok(_)
                    | Err(SessionRunError::Run(
                        RunError::Cancelled | RunError::TurnCancelled { .. } | RunError::InputLimit
                    ))
            );
            if let Ok(mut state) = control.shared.state.lock()
                && matches!(*state, State::Running { .. })
            {
                *state = if reusable {
                    State::Ready
                } else {
                    State::Faulted
                };
            }
            settled.send_replace(Some(reusable));
            if sender.send(result).is_err() {
                tracing::debug!("Session invocation settled after caller stopped waiting");
            }
        });
        receiver.await.map_err(|_| StopError::Unsettled)?
    }

    /// Stop and consume the local session, attempting terminal cleanup even when
    /// reusable Stop failed. A dropped close wait leaves the cleanup task owned.
    ///
    /// # Errors
    /// Report unconfirmed Stop or terminal cleanup. A stuck root remains polled
    /// by its owner; this wait can outlive the Stop deadline while joining it.
    pub async fn close(mut self) -> Result<(), CommandError> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        close_owned(session, self.control.clone())
            .await
            .map_err(|_| CommandError::Stop(StopError::Unsettled))?
    }
}

impl Drop for ReusableSession {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            close_owned(session, self.control.clone());
        }
    }
}

impl StopControl {
    /// Cancel all work owned by this session and wait for one shared deadline.
    /// Repeated concurrent calls share the same stop and deadline. Idle Stop also
    /// reaches commands retained by completed children. Successful settlement
    /// reopens admission with fresh controls, preserving history, files and output.
    /// Dropping this wait leaves settlement supervised. Any unconfirmed settlement
    /// permanently faults reuse, even if cleanup later succeeds.
    /// The deadline is the sum of the engine's validated settlement and shutdown
    /// budgets, shared by all owners rather than renewed for each child or command.
    ///
    /// # Errors
    /// Report faulted/closed state or unconfirmed settlement. Never implies rollback
    /// or termination of already-sent HTTP calls and effects outside owned groups.
    pub async fn stop(&self) -> Result<(), StopError> {
        let mut result = self.request(StopMode::Reusable)?;
        let outcome = result
            .wait_for(Option::is_some)
            .await
            .map_err(|_| StopError::Unsettled)?;
        (*outcome).ok_or(StopError::Unsettled)?
    }

    fn request(
        &self,
        mode: StopMode,
    ) -> Result<watch::Receiver<Option<Result<(), StopError>>>, StopError> {
        let mut state = self.shared.state.lock().map_err(|_| StopError::Faulted)?;
        if let State::Stopping { result } = &*state {
            let result = result.clone();
            if matches!(mode, StopMode::Closing) {
                *state = State::Closing;
            }
            return Ok(result);
        }
        if matches!(*state, State::Closing | State::Closed) {
            return Err(StopError::Closed);
        }
        let faulted = matches!(*state, State::Faulted);
        let completion = if let State::Running {
            cancellation,
            completion,
        } = &*state
        {
            cancellation.cancel();
            Some(completion.clone())
        } else {
            None
        };
        let deadline = Instant::now() + self.shared.timeout;
        let (sender, receiver) = watch::channel(None);
        *state = match mode {
            StopMode::Reusable => State::Stopping {
                result: receiver.clone(),
            },
            StopMode::Closing => State::Closing,
        };
        let signal_failed = self.shared.signal().is_err();
        let control = self.clone();
        tokio::spawn(async move {
            let settlement = control.shared.settle(completion, deadline);
            tokio::pin!(settlement);
            let result = match tokio::time::timeout_at(deadline, &mut settlement).await {
                Ok(Ok(())) if !faulted && !signal_failed && Instant::now() < deadline => Ok(()),
                Ok(_) => Err(StopError::Unsettled),
                Err(_) => {
                    control.finish(&sender, Err(StopError::Unsettled));
                    if settlement.await.is_err() {
                        tracing::error!("Session cleanup remains unconfirmed after Stop timeout");
                    }
                    return;
                }
            };
            control.finish(&sender, result);
        });
        Ok(receiver)
    }

    fn finish(
        &self,
        sender: &watch::Sender<Option<Result<(), StopError>>>,
        mut result: Result<(), StopError>,
    ) {
        match self.shared.state.lock() {
            Ok(mut state) if result.is_ok() && matches!(*state, State::Stopping { .. }) => {
                result = self.shared.resume();
                if result.is_ok() {
                    *state = State::Ready;
                } else if self.shared.signal().is_err() {
                    tracing::error!("Session admission could not be closed after failed resume");
                }
            }
            Err(_) => result = Err(StopError::Unsettled),
            Ok(_) => {}
        }
        sender.send_replace(Some(result));
    }
}

struct Control {
    state: BlockingMutex<State>,
    agents: AgentManager,
    factory: Arc<LocalAgentFactory>,
    environment: Arc<ProjectEnvironment>,
    mcp: McpManager,
    timeout: Duration,
}

enum State {
    Ready,
    Running {
        cancellation: CancellationToken,
        completion: watch::Receiver<Option<bool>>,
    },
    Stopping {
        result: watch::Receiver<Option<Result<(), StopError>>>,
    },
    Faulted,
    Closing,
    Closed,
}

enum StopMode {
    Reusable,
    Closing,
}

impl Control {
    fn signal(&self) -> Result<(), StopError> {
        let environment = self.environment.request_stop();
        let factory = self.factory.request_stop();
        let mcp = self.mcp.request_shutdown();
        let agents = self.agents.request_stop();
        if environment.is_err() || factory.is_err() || mcp.is_err() || agents.is_err() {
            Err(StopError::Unsettled)
        } else {
            Ok(())
        }
    }

    async fn settle(
        &self,
        completion: Option<watch::Receiver<Option<bool>>>,
        deadline: Instant,
    ) -> Result<(), StopError> {
        let root = async {
            if let Some(mut completion) = completion {
                let result = completion
                    .wait_for(Option::is_some)
                    .await
                    .map_err(|_| StopError::Unsettled)?;
                if *result != Some(true) {
                    return Err(StopError::Unsettled);
                }
            }
            Ok(())
        };
        let children = async {
            let agents = self.agents.settle(deadline).await;
            let environments = self.factory.settle(deadline).await;
            agents.and(environments).map_err(|_| StopError::Unsettled)
        };
        let (root, children, environment, mcp) = tokio::join!(
            root,
            children,
            self.environment.settle(deadline),
            self.mcp.settle(deadline)
        );
        root?;
        children?;
        environment.map_err(|_| StopError::Unsettled)?;
        mcp.map_err(|_| StopError::Unsettled)
    }

    fn resume(&self) -> Result<(), StopError> {
        self.factory.resume().map_err(|_| StopError::Unsettled)?;
        self.environment
            .resume()
            .map_err(|_| StopError::Unsettled)?;
        self.mcp.resume().map_err(|_| StopError::Unsettled)?;
        self.agents.resume().map_err(|_| StopError::Unsettled)
    }
}

fn close_owned(
    session: Arc<Mutex<Option<Session>>>,
    control: StopControl,
) -> tokio::task::JoinHandle<Result<(), CommandError>> {
    let stop = control.request(StopMode::Closing);
    tokio::spawn(async move {
        let stopped = match stop {
            Ok(mut result) => match result.wait_for(Option::is_some).await {
                Ok(result) => (*result).unwrap_or(Err(StopError::Unsettled)),
                Err(_) => Err(StopError::Unsettled),
            },
            Err(error) => Err(error),
        };
        let mut owned = session.lock().await;
        let cleanup = match owned.take() {
            Some(session) => session.close().await,
            None => Ok(()),
        };
        if let Ok(mut state) = control.shared.state.lock() {
            *state = State::Closed;
        }
        cleanup?;
        stopped.map_err(CommandError::Stop)
    })
}
