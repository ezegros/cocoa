//! Stable ACP v1 over stdio. Local sessions own execution; this module owns the wire.

mod transport;
mod updates;

use agent_client_protocol::v1::{
    Responder,
    schema::{
        self, CancelNotification, ContentBlock, InitializeRequest, InitializeResponse,
        NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, StopReason,
    },
};
use agent_client_protocol::{Agent, Client, ConnectTo, Error};
use cocoa::{
    config,
    mcp::{HttpGrant, McpManager, RuntimeGrant, StdioGrant},
    session::{ReusableSession, Session, SessionRunError},
};
use cocoa_core::engine::{RunError, RunRequest};
use secrecy::SecretString;
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

type Connection = agent_client_protocol::v1::ConnectionTo<Client>;
const SESSIONS_MAX: usize = 4;
const DELIVERY_ENTRIES: usize = 256;
const DELIVERY_BYTES: usize = 1024 * 1024;

pub(crate) fn run(
    selection: config::Selection,
    data_directory: Option<PathBuf>,
) -> io::Result<ExitCode> {
    // No SDK/provider payload tracing, even when RUST_LOG requests verbose logs.
    // Diagnostics below are fixed strings; stdout belongs solely to the protocol.
    cocoa_tools::process_guard::enable()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(tokio::task::LocalSet::new().run_until(serve(selection, data_directory)))
}

async fn serve(
    selection: config::Selection,
    data_directory: Option<PathBuf>,
) -> io::Result<ExitCode> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let shared = Arc::new(Shared {
        selection,
        data_directory,
        registry: Mutex::new(Registry::default()),
        tasks: Mutex::new(JoinSet::new()),
        gate: Arc::new(transport::Gate::new()),
    });
    let new_shared = shared.clone();
    let prompt_shared = shared.clone();
    let cancel_shared = shared.clone();
    let agent = Agent
        .v1()
        .on_receive_request(
            async |_: InitializeRequest, responder, _connection| {
                responder.respond(
                    InitializeResponse::new(agent_client_protocol::schema::ProtocolVersion::V1)
                        .agent_info(schema::Implementation::new(
                            "cocoa",
                            env!("CARGO_PKG_VERSION"),
                        ))
                        .agent_capabilities(
                            schema::AgentCapabilities::new()
                                .mcp_capabilities(schema::McpCapabilities::new().http(true)),
                        ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, connection| {
                let grants = match grants(request) {
                    Ok(grants) => grants,
                    Err(error) => return responder.respond_with_error(error),
                };
                let mut tasks = new_shared
                    .tasks
                    .lock()
                    .map_err(|_| Error::internal_error())?;
                while let Some(result) = tasks.try_join_next() {
                    if result.is_err() {
                        new_shared.gate.fail();
                    }
                }
                {
                    let mut registry = new_shared
                        .registry
                        .lock()
                        .map_err(|_| Error::internal_error())?;
                    if new_shared.gate.closed.is_cancelled()
                        || registry.sessions.len() + registry.opening >= SESSIONS_MAX
                    {
                        return responder.respond_with_error(Error::invalid_request());
                    }
                    registry.opening += 1;
                }
                let shared = new_shared.clone();
                tasks.spawn_local(async move {
                    open(shared, grants, responder, connection).await;
                });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, _connection| {
                let registry = prompt_shared
                    .registry
                    .lock()
                    .map_err(|_| Error::internal_error())?;
                let Some(handle) = registry.sessions.get(request.session_id.0.as_ref()) else {
                    return responder.respond_with_error(Error::invalid_params());
                };
                let input = match input(request.prompt, handle.input_bytes) {
                    Ok(input) => input,
                    Err(error) => return responder.respond_with_error(error),
                };
                let mut phase = handle.phase.lock().map_err(|_| Error::internal_error())?;
                let Phase::Ready(stop) = &*phase else {
                    return responder.respond_with_error(Error::invalid_request());
                };
                if stop.is_cancelled() || prompt_shared.gate.closed.is_cancelled() {
                    return responder.respond_with_error(Error::invalid_request());
                }
                *phase = Phase::Running(stop.clone());
                if handle.sender.try_send(Prompt { input, responder }).is_err() {
                    prompt_shared.gate.fail();
                }
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |request: CancelNotification, _connection| {
                {
                    let registry = cancel_shared
                        .registry
                        .lock()
                        .map_err(|_| Error::internal_error())?;
                    if let Some(handle) = registry.sessions.get(request.session_id.0.as_ref()) {
                        let phase = handle.phase.lock().map_err(|_| Error::internal_error())?;
                        match &*phase {
                            Phase::Ready(stop) | Phase::Running(stop) => stop.cancel(),
                            Phase::Faulted => {}
                        }
                    }
                }
                cancel_shared.gate.cancel_dispatched()
            },
            agent_client_protocol::on_receive_notification!(),
        );
    let (channel, driver) = ConnectTo::<Client>::into_channel_and_future(agent);
    let Some(driver) = driver else {
        return Err(io::Error::other("ACP driver unavailable"));
    };
    tokio::select! {
        () = transport::exchange(shared.gate.clone(), channel, driver) => {}
        _ = interrupt.recv() => shared.gate.closed.cancel(),
        _ = terminate.recv() => shared.gate.closed.cancel(),
    }
    shared.gate.closed.cancel();
    let mut tasks = std::mem::take(
        &mut *shared
            .tasks
            .lock()
            .map_err(|_| io::Error::other("ACP ownership failed"))?,
    );
    while let Some(result) = tasks.join_next().await {
        if result.is_err() {
            shared.gate.fail();
        }
    }
    cocoa_oauth::finish_refreshes().await;
    if shared.gate.failed() {
        eprintln!(
            "cocoa acp: connection or session cleanup failed; external effects may be unknown"
        );
        Ok(ExitCode::FAILURE)
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

struct Shared {
    selection: config::Selection,
    data_directory: Option<PathBuf>,
    registry: Mutex<Registry>,
    tasks: Mutex<JoinSet<()>>,
    gate: Arc<transport::Gate>,
}

#[derive(Default)]
struct Registry {
    opening: usize,
    sessions: BTreeMap<String, Arc<Handle>>,
}

struct Handle {
    phase: Mutex<Phase>,
    sender: mpsc::Sender<Prompt>,
    input_bytes: usize,
}
enum Phase {
    Ready(CancellationToken),
    Running(CancellationToken),
    Faulted,
}
struct Prompt {
    input: String,
    responder: Responder<PromptResponse>,
}
struct Grants {
    directory: PathBuf,
    servers: BTreeMap<String, RuntimeGrant>,
}

async fn open(
    shared: Arc<Shared>,
    grants: Grants,
    responder: Responder<NewSessionResponse>,
    connection: Connection,
) {
    let result = prepare(&shared, grants).await;
    if let Ok(mut registry) = shared.registry.lock() {
        registry.opening -= 1;
    } else {
        shared.gate.fail();
    }
    let (session, attachment, streams) = match result {
        Ok(result) => result,
        Err(error) => {
            if responder.respond_with_error(error).is_err() && !shared.gate.closed.is_cancelled() {
                shared.gate.fail();
            }
            return;
        }
    };
    let input_bytes = session.input_bytes;
    let mcp = session.mcp.clone();
    let session = session.into_reusable();
    if shared.gate.closed.is_cancelled() {
        if session.close().await.is_err() {
            shared.gate.fail();
        }
        return;
    }
    let id = schema::SessionId::new(attachment.public_id().to_string());
    let mut delivery = updates::Deliveries::new(
        streams,
        attachment.root_agent(),
        id.clone(),
        connection,
        shared.gate.clone(),
    );
    let (sender, mut receiver) = mpsc::channel(1);
    let mut stop = CancellationToken::new();
    let handle = Arc::new(Handle {
        phase: Mutex::new(Phase::Ready(stop.clone())),
        sender,
        input_bytes,
    });
    if let Ok(mut registry) = shared.registry.lock() {
        registry.sessions.insert(id.to_string(), handle.clone());
    } else {
        shared.gate.fail();
    }
    if responder
        .respond(NewSessionResponse::new(id.clone()))
        .is_err()
    {
        shared.gate.fail();
    }
    let mut interval = tokio::time::interval(Duration::from_millis(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut faulted = false;
    let mut failure_response = None;
    loop {
        tokio::select! {
            biased;
            () = shared.gate.closed.cancelled() => break,
            request = receiver.recv() => {
                let Some(request) = request else { break; };
                let (result, fault) = prompt(&session, &mcp, request.input, &stop, &shared.gate, &mut delivery).await;
                faulted |= fault;
                if faulted { failure_response = Some(request.responder); break; }
                if request.responder.respond_with_result(result).is_err() && !shared.gate.closed.is_cancelled() { shared.gate.fail(); }
                stop = CancellationToken::new();
                if let Ok(mut phase) = handle.phase.lock() { *phase = Phase::Ready(stop.clone()); } else { shared.gate.fail(); }
            }
            () = stop.cancelled() => {
                let control = session.stop_control();
                let settlement = control.stop();
                tokio::pin!(settlement);
                loop {
                    tokio::select! {
                        result = &mut settlement => { faulted |= result.is_err(); break; }
                        _ = interval.tick() => { if delivery.drain(true).is_err() { faulted = true; } }
                    }
                }
                faulted |= delivery.drain(true).is_err();
                if faulted { break; }
                stop = CancellationToken::new();
                if let Ok(mut phase) = handle.phase.lock() { *phase = Phase::Ready(stop.clone()); } else { shared.gate.fail(); }
            }
            _ = interval.tick() => if delivery.drain(false).is_err() { faulted = true; break; },
        }
    }
    if let Ok(mut phase) = handle.phase.lock() {
        *phase = Phase::Faulted;
    } else {
        shared.gate.fail();
    }
    if faulted && !shared.gate.closed.is_cancelled() {
        delivery.failed_notice();
    }
    let close = session.close();
    tokio::pin!(close);
    loop {
        tokio::select! {
            result = &mut close => { if result.is_err() { faulted = true; shared.gate.cleanup_failed(); } break; }
            _ = interval.tick(), if !shared.gate.closed.is_cancelled() => { if delivery.drain(true).is_err() { faulted = true; } }
        }
    }
    if !shared.gate.closed.is_cancelled() && delivery.drain(true).is_err() {
        if !faulted {
            delivery.failed_notice();
        }
        faulted = true;
    }
    if let Some(responder) = failure_response
        && responder
            .respond_with_error(Error::internal_error())
            .is_err()
        && !shared.gate.closed.is_cancelled()
    {
        shared.gate.fail();
    }
    if let Ok(mut registry) = shared.registry.lock() {
        // Keep a failed slot charged to the connection. Its closed owner cannot
        // be reused, and repeated failures cannot bypass the live-session bound.
        if !faulted {
            registry.sessions.remove(id.0.as_ref());
        }
    } else {
        shared.gate.fail();
    }
}

async fn prepare(
    shared: &Shared,
    grants: Grants,
) -> Result<
    (
        Session,
        cocoa::persistence::SessionAttachment,
        mpsc::Receiver<cocoa::session::AgentDelivery>,
    ),
    Error,
> {
    let alias = shared.selection.alias.clone();
    let model = shared.selection.model.clone();
    let thinking = shared.selection.thinking;
    let choice = shared.selection.choice;
    let configuration =
        tokio::task::spawn_blocking(move || config::load_selection(alias, model, thinking, choice))
            .await
            .map_err(|_| Error::internal_error())?
            .map_err(configuration_error)?;
    if shared.gate.closed.is_cancelled() {
        return Err(Error::request_cancelled());
    }
    let mcp = config::mcp_manager().map_err(configuration_error)?;
    mcp.configure(configuration.mcp_servers.clone())
        .map_err(|_| Error::invalid_params())?;
    mcp.configure_runtime_grants(grants.servers)
        .map_err(|_| Error::invalid_params())?;
    let attachment =
        crate::session_data::create(shared.data_directory.as_deref(), &grants.directory)
            .await
            .map_err(|_| Error::invalid_params())?;
    let (session, streams) = Session::new_with_delivery(
        configuration,
        attachment.clone(),
        Some(mcp),
        DELIVERY_ENTRIES,
        DELIVERY_BYTES,
    )
    .await
    .map_err(|error| {
        if error.cleanup_unconfirmed() {
            shared.gate.fail();
        }
        match error {
            cocoa::session::CommandError::Config(error) => configuration_error(error),
            _ => Error::internal_error(),
        }
    })?;
    Ok((session, attachment, streams))
}

async fn prompt(
    session: &ReusableSession,
    mcp: &McpManager,
    input: String,
    stop: &CancellationToken,
    gate: &transport::Gate,
    delivery: &mut updates::Deliveries,
) -> (Result<PromptResponse, Error>, bool) {
    let execution = async {
        if stop.is_cancelled() {
            return Err(SessionRunError::Run(RunError::Cancelled));
        }
        // Stop revokes connected identities while retaining grants. Reconnect only
        // before a new turn; never replay a tool call or revive its old function.
        mcp.connect_all()
            .await
            .map_err(|_| SessionRunError::Run(RunError::Stopped))?;
        if stop.is_cancelled() {
            return Err(SessionRunError::Run(RunError::Cancelled));
        }
        session
            .run(RunRequest {
                input: input.into(),
            })
            .await
    };
    let control = session.stop_control();
    let settlement = async {
        stop.cancelled().await;
        control.stop().await
    };
    tokio::pin!(execution, settlement);
    let mut result = None;
    let mut settled = None;
    let mut faulted = false;
    let mut closing = false;
    let mut interval = tokio::time::interval(Duration::from_millis(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if result.is_some() && (!stop.is_cancelled() || settled.is_some()) {
            break;
        }
        tokio::select! {
            biased;
            () = gate.closed.cancelled(), if !closing => { closing = true; stop.cancel(); }
            outcome = &mut execution, if result.is_none() => result = Some(outcome),
            outcome = &mut settlement, if settled.is_none() => { faulted |= outcome.is_err(); settled = Some(outcome); }
            _ = interval.tick() => if delivery.drain(stop.is_cancelled()).is_err() { faulted = true; stop.cancel(); },
        }
    }
    if !closing {
        faulted |= delivery.drain(stop.is_cancelled()).is_err();
    }
    if faulted {
        return (Err(Error::internal_error()), true);
    }
    match result {
        Some(Ok(_)) => (Ok(PromptResponse::new(StopReason::EndTurn)), false),
        Some(Err(SessionRunError::Run(RunError::Cancelled | RunError::TurnCancelled { .. })))
            if matches!(settled, Some(Ok(()))) =>
        {
            (Ok(PromptResponse::new(StopReason::Cancelled)), false)
        }
        _ => (Err(Error::internal_error()), true),
    }
}

fn configuration_error(error: config::ConfigError) -> Error {
    match error {
        config::ConfigError::Credential
        | config::ConfigError::AliasRequired
        | config::ConfigError::ProviderReference
        | config::ConfigError::Auth(_)
        | config::ConfigError::OAuth(_) => Error::auth_required(),
        _ => Error::invalid_params(),
    }
}

fn grants(request: NewSessionRequest) -> Result<Grants, Error> {
    if !request.cwd.is_absolute()
        || request
            .cwd
            .to_str()
            .is_none_or(|path| path.len() > 4096 || path.contains('\0'))
        || !request.additional_directories.is_empty()
        || request.system_prompt.is_some()
        || request.mcp_servers.len() > 16
    {
        return Err(Error::invalid_params());
    }
    let mut servers = BTreeMap::new();
    for server in request.mcp_servers {
        let (name, grant) = match server {
            schema::McpServer::Http(server) => {
                let mut headers = BTreeMap::new();
                for header in server.headers {
                    if headers
                        .insert(
                            header.name.to_ascii_lowercase(),
                            SecretString::from(header.value),
                        )
                        .is_some()
                    {
                        return Err(Error::invalid_params());
                    }
                }
                (
                    server.name,
                    RuntimeGrant::Http(
                        HttpGrant::new(&server.url, headers)
                            .map_err(|_| Error::invalid_params())?,
                    ),
                )
            }
            schema::McpServer::Stdio(server) => {
                let mut environment = BTreeMap::new();
                for variable in server.env {
                    if environment
                        .insert(variable.name, SecretString::from(variable.value))
                        .is_some()
                    {
                        return Err(Error::invalid_params());
                    }
                }
                (
                    server.name,
                    RuntimeGrant::Stdio(
                        StdioGrant::new(
                            server.command,
                            server.args,
                            request.cwd.clone(),
                            environment,
                        )
                        .map_err(|_| Error::invalid_params())?,
                    ),
                )
            }
            _ => return Err(Error::invalid_params()),
        };
        if servers.insert(name, grant).is_some() {
            return Err(Error::invalid_params());
        }
    }
    Ok(Grants {
        directory: request.cwd,
        servers,
    })
}

fn input(blocks: Vec<ContentBlock>, limit: usize) -> Result<String, Error> {
    let mut text = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text(content) => text.push_str(&content.text),
            ContentBlock::ResourceLink(resource) => {
                text.push_str("\nResource link: ");
                text.push_str(
                    &serde_json::to_string(&resource).map_err(|_| Error::invalid_params())?,
                );
                text.push('\n');
            }
            _ => return Err(Error::invalid_params()),
        }
        if text.len() > limit {
            return Err(Error::invalid_params());
        }
    }
    if text.trim().is_empty() {
        return Err(Error::invalid_params());
    }
    Ok(text)
}
