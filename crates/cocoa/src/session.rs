//! Owned local sessions, opt-in reusable Stop and consuming terminal cleanup.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[path = "startup_model.rs"]
pub(crate) mod startup_model;

mod stop;
pub use stop::{ReusableSession, SessionRunError, StopControl, StopError};

use crate as cocoa;
use crate::{agent_factory, config};
use cocoa::{
    agents::{AgentLimits, AgentManager, AgentUpdates},
    persistence::SessionAttachment,
};
use cocoa_core::{
    capability::CapabilityError,
    delivery::{DeliveryMonitor, DeliveryPublisher, DeliveryReceiver, DeliverySettingsError},
    engine::{Engine, EngineAdapters, EventPublisher, RunError, ShutdownError},
    store::AgentId,
};
use cocoa_quickjs::{QuickJsExecutor, QuickJsOptions};
use cocoa_tools::{
    CodingCapabilities, CodingLimits, LocalConfiguration, LocalEnvironment, ProjectEnvironment,
};

/// A local engine and all resources owned by its root and depth-one children.
/// Native callers own root-turn cancellation and consuming `close`; callers needing
/// session-wide cancellation transfer ownership through `into_reusable`.
pub struct Session {
    pub engine: Engine,
    pub events: EventPublisher,
    pub agent_updates: AgentUpdates,
    pub input_bytes: usize,
    pub message_steering: bool,
    pub mcp: cocoa::mcp::McpManager,
    agents: AgentManager,
    factory: Arc<agent_factory::LocalAgentFactory>,
    environment: Arc<ProjectEnvironment>,
    shutdown_timeout: Duration,
    stop_timeout: Duration,
}

/// Complete events from one admitted engine, including commands retained after a turn.
/// Receivers are independent of the lossy terminal observations.
pub struct AgentDelivery {
    pub agent: AgentId,
    pub receiver: DeliveryReceiver,
    pub monitor: DeliveryMonitor,
}

#[derive(Clone)]
pub(crate) struct DeliverySettings {
    pub entries: usize,
    pub bytes: usize,
    pub sender: tokio::sync::mpsc::Sender<AgentDelivery>,
}

impl Session {
    /// Build a root session with fresh coding tools and a private runtime.
    /// Check project paths before allocating the local backend, and finish
    /// environment setup and capability binding before starting JavaScript.
    /// A returned session must be consumed by `close`.
    /// A supplied MCP manager must belong to this session. Applying native settings
    /// preserves its runtime grants and rejects names shared by the two sources.
    ///
    /// # Errors
    /// Report invalid configuration, unavailable project paths, adapter setup or
    /// history restoration failures. Setup failures attempt agent, environment and
    /// MCP cleanup; cleanup errors take precedence over the setup error.
    pub async fn new(
        configuration: config::Configuration,
        attachment: SessionAttachment,
        mcp: Option<cocoa::mcp::McpManager>,
    ) -> Result<Self, CommandError> {
        Self::create(configuration, attachment, mcp, None).await
    }

    /// Build a session with reliable, bounded delivery directly from the root and
    /// every admitted child. Each engine gets its own entry/byte budget. The
    /// receiver registry holds at most the root plus 32 retained children.
    /// Consumers must drain events and monitor failures even between invocations;
    /// delivery failure does not stop execution. This does not enable replay.
    ///
    /// # Errors
    /// Report invalid delivery bounds or the same setup/cleanup failures as `new`.
    pub async fn new_with_delivery(
        configuration: config::Configuration,
        attachment: SessionAttachment,
        mcp: Option<cocoa::mcp::McpManager>,
        entries: usize,
        bytes: usize,
    ) -> Result<(Self, tokio::sync::mpsc::Receiver<AgentDelivery>), CommandError> {
        let (publisher, receiver) = DeliveryPublisher::channel(entries, bytes)?;
        let (sender, deliveries) = tokio::sync::mpsc::channel(33);
        sender
            .try_send(AgentDelivery {
                agent: attachment.root_agent(),
                receiver,
                monitor: publisher.monitor(),
            })
            .map_err(|_| CommandError::Agents(CapabilityError::Cancelled))?;
        let session = Self::create(
            configuration,
            attachment,
            mcp,
            Some((
                publisher,
                DeliverySettings {
                    entries,
                    bytes,
                    sender,
                },
            )),
        )
        .await?;
        Ok((session, deliveries))
    }

    async fn create(
        configuration: config::Configuration,
        attachment: SessionAttachment,
        mcp: Option<cocoa::mcp::McpManager>,
        delivery: Option<(DeliveryPublisher, DeliverySettings)>,
    ) -> Result<Self, CommandError> {
        let mcp = match mcp {
            Some(mcp) => mcp,
            None => config::mcp_manager()?,
        };
        let mut setup = McpSetup(Some(mcp.clone()));
        let result = Self::build(configuration, attachment, mcp.clone(), delivery).await;
        if result.is_err() {
            mcp.shutdown().await?;
        }
        setup.0.take();
        result
    }

    async fn build(
        mut configuration: config::Configuration,
        attachment: SessionAttachment,
        mcp: cocoa::mcp::McpManager,
        delivery: Option<(DeliveryPublisher, DeliverySettings)>,
    ) -> Result<Self, CommandError> {
        let resumed = attachment.is_resumed();
        let working_directory = attachment.working_directory().await?;
        let (working_directory, home) = tokio::task::spawn_blocking(move || {
            let working_directory = std::fs::canonicalize(working_directory)
                .map_err(cocoa_tools::ConfigurationError::Io)?;
            let home = std::env::home_dir();
            // ProjectEnvironment consumes the local backend even when path validation fails.
            if !working_directory.is_dir()
                || working_directory.to_str().is_none()
                || working_directory.components().count() > 256
                || working_directory.as_os_str().len() > 4096
                || home.as_ref().is_some_and(|path| {
                    !path.is_absolute() || path.to_str().is_none_or(|text| text.len() > 4096)
                })
            {
                return Err(cocoa_tools::ConfigurationError::Configuration);
            }
            Ok((working_directory, home))
        })
        .await
        .map_err(|_| CommandError::CodingSetup(cocoa_tools::ConfigurationError::Configuration))?
        .map_err(CommandError::CodingSetup)?;
        crate::catalogue::resolve_limits(&mut configuration.candidates).await;
        for (name, choices) in &configuration.candidates {
            if let Some(first) = choices.first() {
                configuration.aliases.insert(name.clone(), first.clone());
            }
        }
        let store = attachment
            .root_store_with_settings(configuration.store, configuration.effective_settings()?)?;
        mcp.configure(configuration.mcp_servers)?;
        mcp.set_search_provider(configuration.web_search)?;
        if !resumed {
            mcp.connect_all().await?;
        }
        let session_id = format!(
            "{}.{}",
            attachment.public_id().as_str(),
            i64::from(attachment.root_agent())
        );
        let environment = process_environment(&configuration.credential_env_names)?;
        let alias = configuration.alias.clone();
        let compaction = configuration
            .engine
            .compaction()
            .ok_or(config::ConfigError::Bounds)?;
        let provider = Arc::new(startup_model::StartupModel::new(
            configuration
                .candidates
                .get(&alias)
                .ok_or(config::ConfigError::Alias)?
                .clone(),
            &session_id,
            compaction.request_bytes,
            Some(store.clone()),
        )?);
        let input_bytes = configuration.engine.limits().input_bytes;
        let shutdown_timeout = configuration.engine.limits().shutdown_timeout;
        let stop_timeout = configuration.engine.limits().settlement_timeout + shutdown_timeout;
        let (events, _) = EventPublisher::channel(64, 4096).map_err(CommandError::Events)?;
        let factory = Arc::new(
            agent_factory::LocalAgentFactory::new_durable(
                agent_factory::AgentModels {
                    aliases: configuration.candidates,
                    caller: provider.clone(),
                },
                configuration.store,
                compaction,
                working_directory.clone(),
                environment.clone(),
                attachment.clone(),
                mcp.clone(),
            )
            .with_delivery(delivery.as_ref().map(|(_, settings)| settings.clone())),
        );
        let agents = AgentManager::attach(
            AgentLimits {
                active: configuration.agents_active,
                retained: configuration.agents_retained,
            },
            configuration.engine.limits(),
            factory.clone(),
            attachment,
        )
        .await
        .map_err(CommandError::Agents)?;
        let environment = async {
            let environment = LocalEnvironment::new(
                LocalConfiguration {
                    working_directory,
                    shell: "/bin/bash".into(),
                    environment,
                    output_directory: std::env::temp_dir(),
                },
                CodingLimits {
                    file_bytes: 1024 * 1024,
                    observed_bytes: 16 * 1024 * 1024,
                    observations: 256,
                    processes: 4,
                    captured_output_bytes: 1024 * 1024,
                    retained_output_bytes: 64 * 1024 * 1024,
                    preview_lines: 200,
                    default_timeout: Duration::from_secs(600),
                },
            )
            .await?;
            ProjectEnvironment::new(environment, home)
        }
        .await;
        let environment = match environment {
            Ok(environment) => {
                Arc::new(environment.with_instruction_acceptance(Arc::new(store.clone())))
            }
            Err(error) => {
                agents
                    .shutdown()
                    .await
                    .map_err(CommandError::AgentCleanup)?;
                return Err(CommandError::CodingSetup(error));
            }
        };
        let engine = async {
            let capabilities = agents
                .bind(
                    alias,
                    mcp.bind(Arc::new(CodingCapabilities::new(environment.clone()))),
                )
                .map_err(CommandError::Agents)?;
            let executor = QuickJsExecutor::new(QuickJsOptions {
                memory_bytes: 16 * 1024 * 1024,
                stack_bytes: 256 * 1024,
                feedback: cocoa_quickjs::FeedbackLimits {
                    output_bytes: 64 * 1024,
                    printed_bytes: 8 * 1024,
                    error_bytes: 2 * 1024,
                    print_calls: 32,
                },
            })
            .await
            .map_err(CommandError::Executor)?;
            let adapters = EngineAdapters {
                model: provider,
                executor: Box::new(executor),
                capabilities,
                context: agents.bind_context(environment.clone()),
                store: Arc::new(store),
            };
            if resumed {
                Engine::resume(configuration.engine, adapters, Some(events.clone()))
                    .await
                    .map_err(CommandError::Resume)
            } else {
                Ok(Engine::new(
                    configuration.engine,
                    adapters,
                    Some(events.clone()),
                ))
            }
        }
        .await;
        let engine = match engine {
            Ok(engine) => engine,
            Err(error) => {
                let agents_cleanup = agents.shutdown().await;
                let environment_cleanup = environment.close().await;
                agents_cleanup.map_err(CommandError::AgentCleanup)?;
                environment_cleanup.map_err(CommandError::CodingCleanup)?;
                return Err(error);
            }
        };
        let engine = match delivery {
            Some((publisher, _)) => engine.with_delivery(publisher),
            None => engine,
        };
        Ok(Self {
            engine,
            events,
            agent_updates: agents.subscribe(),
            input_bytes,
            message_steering: configuration.message_steering,
            mcp,
            agents,
            factory,
            environment,
            shutdown_timeout,
            stop_timeout,
        })
    }

    /// Transfer execution to a reusable owner with independently reachable Stop.
    /// Native callers may instead keep using `engine` and consuming `close`.
    #[must_use]
    pub fn into_reusable(self) -> ReusableSession {
        ReusableSession::new(self)
    }

    /// Check whether admitted child work has yet to settle.
    ///
    /// # Errors
    /// Report closed, stopping or faulted child coordination.
    pub async fn has_active_agents(&self) -> Result<bool, CommandError> {
        self.agents
            .has_active_agents()
            .await
            .map_err(CommandError::Agents)
    }

    /// Signal MCP shutdown, then attempt engine, child-agent, coding-environment
    /// and MCP cleanup in that order. The retained manager can be reused afterward.
    /// Earlier failures never skip later cleanup; environment cleanup is bounded
    /// by the configured shutdown timeout.
    ///
    /// # Errors
    /// Return the first cleanup error in that order, including an environment
    /// deadline expiry. An error does not confirm that all resources settled.
    pub async fn close(self) -> Result<(), CommandError> {
        let mcp_signal = self.mcp.request_shutdown();
        let engine = self.engine.shutdown().await;
        let agents = self.agents.shutdown().await;
        let environment =
            tokio::time::timeout(self.shutdown_timeout, self.environment.close()).await;
        let mcp = self.mcp.shutdown().await;
        engine.map_err(CommandError::Shutdown)?;
        agents.map_err(CommandError::AgentCleanup)?;
        match environment {
            Ok(result) => result.map_err(CommandError::CodingCleanup),
            Err(_) => Err(CommandError::CodingCleanup(CapabilityError::Unsettled {
                message: "Coding environment cleanup did not settle before its deadline".into(),
            })),
        }?;
        mcp_signal?;
        mcp?;
        Ok(())
    }
}

struct McpSetup(Option<cocoa::mcp::McpManager>);

impl Drop for McpSetup {
    fn drop(&mut self) {
        if let Some(manager) = &self.0
            && let Err(error) = manager.request_shutdown()
        {
            tracing::error!(%error, "MCP setup cleanup could not be signalled");
        }
    }
}

/// Session construction, execution and cleanup failures shared by local callers.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error(transparent)]
    Delivery(#[from] DeliverySettingsError),
    #[error(transparent)]
    Persistence(#[from] cocoa::persistence::PersistenceError),
    #[error("cannot restore engine: {0}")]
    Resume(#[source] cocoa_core::engine::ResumeError),
    #[error(transparent)]
    Mcp(#[from] cocoa::mcp::McpError),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
    #[error("selected process environment must be UTF-8 and at most 8192 bytes per value")]
    Environment,
    #[error("cannot initialize local coding tools")]
    CodingSetup(#[source] cocoa_tools::ConfigurationError),
    #[error("cannot initialize agent management")]
    Agents(#[source] CapabilityError),
    #[error("agent cleanup failed")]
    AgentCleanup(#[source] CapabilityError),
    #[error("local coding cleanup failed")]
    CodingCleanup(#[source] CapabilityError),
    #[error("cannot initialize live observations")]
    Events(#[source] cocoa_core::engine::EventSettingsError),
    #[error("JavaScript runtime setup failed")]
    Executor(#[source] cocoa_quickjs::QuickJsError),
    #[error("shutdown failed")]
    Shutdown(#[source] ShutdownError),
    #[error(transparent)]
    Stop(#[from] StopError),
}

impl CommandError {
    /// Whether another session could overlap work whose termination is unconfirmed.
    pub fn cleanup_unconfirmed(&self) -> bool {
        matches!(
            self,
            Self::AgentCleanup(_)
                | Self::CodingCleanup(_)
                | Self::Mcp(cocoa::mcp::McpError::Cleanup)
                | Self::Shutdown(_)
                | Self::Stop(_)
                | Self::Executor(cocoa_quickjs::QuickJsError::Initialization { .. })
                | Self::Resume(cocoa_core::engine::ResumeError::Settlement { .. })
        )
    }
}

/// Caller-facing reason for one invocation failure, naming the deadline bound that fired.
#[must_use]
pub fn run_description(error: &RunError) -> String {
    match error {
        RunError::Cancelled | RunError::TurnCancelled { .. } => "cancelled".to_owned(),
        RunError::Deadline { cause } => cause.to_string(),
        RunError::Settlement { .. } => "invocation and settlement failed".to_owned(),
        RunError::Model(_) => "model provider failed".to_owned(),
        RunError::Compaction(_) => "automatic compaction failed; history retained".to_owned(),
        RunError::InputLimit | RunError::OutputLimit | RunError::CellLimit | RunError::Budget => {
            "budget exhausted".to_owned()
        }
        RunError::Store(_) => "store failed".to_owned(),
        RunError::Execution(_) => "execution failed".to_owned(),
        RunError::Context(cocoa_core::context::ContextError::Unavailable { message }) => {
            message.clone()
        }
        RunError::Context(_) => "context assembly failed".to_owned(),
        RunError::Stopped => "engine stopped".to_owned(),
    }
}

fn process_environment(
    credential_names: &[String],
) -> Result<BTreeMap<String, String>, CommandError> {
    let mut environment = BTreeMap::new();
    for name in [
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
    ] {
        if credential_names.iter().any(|credential| credential == name) {
            continue;
        }
        match std::env::var(name) {
            Ok(value) if value.len() <= 8192 => {
                environment.insert(name.into(), value);
            }
            Err(std::env::VarError::NotPresent) => {}
            Ok(_) | Err(std::env::VarError::NotUnicode(_)) => {
                return Err(CommandError::Environment);
            }
        }
    }
    environment
        .entry("PATH".into())
        .or_insert_with(|| "/usr/bin:/bin".into());
    Ok(environment)
}
