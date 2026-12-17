//! Public MCP contracts against owned executable peers, including failure cleanup.

#[path = "support/process.rs"]
mod process;

use std::{
    collections::BTreeMap,
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use cocoa::mcp::{HttpGrant, McpError, McpManager, RuntimeGrant, Server, StdioGrant};
use cocoa::{config, session};
use cocoa_core::{
    capability::{CapabilityDescription, CapabilityError, CapabilityHost, Effects},
    execution::WorkLimits,
};
use process::CommandExt;
use rustix::process::{Pid, WaitId, WaitIdOptions, test_kill_process, waitid};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[test]
fn stdio_grants_validate_bounds_without_exposing_launch_values() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let executable = executable()?;
    let grant = StdioGrant::new(
        executable.clone(),
        vec!["secret-argument".into()],
        directory.path().into(),
        BTreeMap::from([("TOKEN".into(), "secret-environment".into())]),
    )?;
    let debug = format!("{:?}", RuntimeGrant::Stdio(grant));
    for secret in [
        "secret-argument",
        "secret-environment",
        directory.path().to_str().ok_or("path")?,
    ] {
        assert!(!debug.contains(secret));
    }
    for path in [
        PathBuf::from("relative"),
        PathBuf::from("/nul\0path"),
        PathBuf::from(format!("/{}", "a".repeat(4096))),
    ] {
        assert!(
            StdioGrant::new(
                path.clone(),
                Vec::new(),
                directory.path().into(),
                BTreeMap::new()
            )
            .is_err()
        );
        assert!(StdioGrant::new(executable.clone(), Vec::new(), path, BTreeMap::new()).is_err());
    }
    for arguments in [
        vec![String::new(); 129],
        vec!["x".repeat(8193)],
        vec!["\0".into()],
        vec!["x".repeat(8192); 9],
    ] {
        assert!(
            StdioGrant::new(
                executable.clone(),
                arguments,
                directory.path().into(),
                BTreeMap::new()
            )
            .is_err()
        );
    }
    for name in ["", "1BAD", "BAD=KEY", "BAD-KEY"] {
        assert!(
            StdioGrant::new(
                executable.clone(),
                Vec::new(),
                directory.path().into(),
                BTreeMap::from([(name.into(), "secret".into())])
            )
            .is_err()
        );
    }
    StdioGrant::new(
        executable,
        vec!["x".repeat(8192); 8],
        directory.path().into(),
        BTreeMap::new(),
    )?;
    Ok(())
}

#[tokio::test]
async fn stdio_credentials_and_pipe_isolation() -> Result<(), Box<dyn Error>> {
    if std::env::var_os("MCP_ISOLATION_DRIVER").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "stdio_credentials_and_pipe_isolation",
                "--nocapture",
            ])
            .env("MCP_ISOLATION_DRIVER", "1")
            .env("COCOA_MODEL_SECRET", "parent-model-secret")
            .env("FIXTURE_TOKEN", "parent-server-secret")
            .output_bounded()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for secret in [
            "parent-model-secret",
            "parent-server-secret",
            "blue-server-secret",
            "red-server-secret",
            "private stderr",
            "jsonrpc",
        ] {
            assert!(
                !output.contains(secret),
                "child diagnostics leaked a secret"
            );
        }
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .try_init()
        .map_err(std::io::Error::other)?;
    let blue = Fixture::new("stderr", "blue-server-secret")?;
    let red = Fixture::new("healthy", "red-server-secret")?;
    let cwd = std::env::current_dir()?;
    let (blue_connected, red_connected) =
        tokio::join!(blue.manager.connect("peer"), red.manager.connect("peer"));
    blue_connected?;
    red_connected?;
    assert_eq!(blue.manager.servers()?[0].tools.len(), 2);
    for (fixture, token) in [(&blue, "blue-server-secret"), (&red, "red-server-secret")] {
        let result = fixture.call(json!({"isError":true,"value":"λ"})).await?;
        assert_eq!(result["isError"], true);
        let value = &result["structuredContent"];
        assert_eq!(value["arguments"]["value"], "λ");
        assert_eq!(
            value["directory"],
            json!(fixture.directory.path().canonicalize()?)
        );
        assert_eq!(
            value["argv"],
            json!(["$(touch shell-was-used); * 'quoted'"])
        );
        assert!(!fixture.directory.path().join("shell-was-used").exists());
        assert_eq!(
            value["environment"],
            json!({"PATH":"/usr/bin:/bin","LANG":"C.UTF-8","FIXTURE_TOKEN":token})
        );
        assert!(matches!(
            fixture.manager.begin_auth("peer").await,
            Err(McpError::HeaderAuth)
        ));
        assert!(!fixture.directory.path().join("credentials").exists());
    }
    assert_eq!(std::env::current_dir()?, cwd);
    assert_eq!(std::env::var("FIXTURE_TOKEN")?, "parent-server-secret");
    blue.manager.shutdown().await?;
    blue.assert_reaped()?;
    assert_eq!(
        red.call(json!({"still":"alive"})).await?["structuredContent"]["arguments"]["still"],
        "alive"
    );
    red.manager.shutdown().await?;
    red.assert_reaped()?;
    Ok(())
}

#[tokio::test]
async fn stdio_correlates_concurrent_calls_and_answers_server_requests()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new("reorder", "token")?;
    fixture.manager.connect("peer").await?;
    let inputs = ["first", "second-λ", "third-long", "fourth"];
    let results = futures_util::future::join_all(
        inputs
            .iter()
            .map(|input| fixture.call(json!({"input":input}))),
    )
    .await;
    for (input, result) in inputs.into_iter().zip(results) {
        assert_eq!(result?["structuredContent"]["arguments"]["input"], input);
    }
    fixture.manager.shutdown().await?;
    fixture.assert_reaped()?;

    let fixture = Fixture::new("server-request", "token")?;
    fixture.manager.connect("peer").await?;
    wait_for(&fixture.directory.path().join("answered-sampling")).await?;
    wait_for(&fixture.directory.path().join("answered-ping")).await?;
    fixture.call(json!({})).await?;
    fixture.manager.shutdown().await?;
    fixture.assert_reaped()?;
    Ok(())
}

#[tokio::test]
async fn stdio_failed_setup_is_sanitized_and_reaped() -> Result<(), Box<dyn Error>> {
    for mode in [
        "malformed",
        "oversized",
        "partial",
        "wrong-id",
        "bad-version",
        "bad-catalogue",
    ] {
        let fixture = Fixture::new(mode, "secret")?;
        let result = fixture.manager.connect("peer").await;
        let error = result.err().ok_or("invalid peer connected")?;
        if mode == "oversized" {
            assert!(matches!(error, McpError::Limit));
        } else {
            assert!(
                matches!(error, McpError::Protocol | McpError::Stdio),
                "{mode}: {error}"
            );
        }
        assert!(!format!("{error:?} {error}").contains("secret"));
        assert!(fixture.manager.servers()?[0].tools.is_empty());
        fixture.assert_reaped()?;
        fixture.manager.shutdown().await?;
    }
    let fixture = Fixture::new("healthy", "token")?;
    let grant = StdioGrant::new(
        fixture.directory.path().join("absent-secret-executable"),
        Vec::new(),
        fixture.directory.path().into(),
        BTreeMap::new(),
    )?;
    fixture.manager.configure_runtime_grants(BTreeMap::from([(
        "peer".into(),
        RuntimeGrant::Stdio(grant),
    )]))?;
    assert!(matches!(
        fixture.manager.connect("peer").await,
        Err(McpError::Spawn)
    ));
    fixture.manager.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stdio_call_failures_preserve_uncertainty_and_never_replay() -> Result<(), Box<dyn Error>> {
    for mode in [
        "exit-call",
        "rpc-error",
        "bad-call",
        "bad-result",
        "oversized-call",
        "closed-input",
    ] {
        let fixture = Fixture::new(mode, "private-server-secret")?;
        fixture.manager.connect("peer").await?;
        if mode == "closed-input" {
            wait_for(&fixture.directory.path().join("blocked")).await?;
        }
        let error = fixture
            .call(json!({"mutation":"once"}))
            .await
            .err()
            .ok_or("failed call succeeded")?;
        assert_eq!(error.effects(), Effects::Unknown, "{mode}: {error}");
        assert!(!format!("{error:?} {error}").contains("private-server-secret"));
        fixture.manager.shutdown().await?;
        fixture.assert_reaped()?;
        let count = fixture
            .traffic()?
            .iter()
            .filter(|value| value["method"] == "tools/call")
            .count();
        assert_eq!(count, usize::from(mode != "closed-input"));
    }
    Ok(())
}

#[tokio::test]
async fn stdio_frames_enforce_the_newline_inclusive_byte_limit() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new("frame-boundary", "token")?;
    fixture.manager.connect("peer").await?;
    assert!(
        matches!(fixture.call(json!({"large":"x".repeat(1024 * 1024)})).await,
        Err(CapabilityError::Tool { message, .. }) if message == McpError::Limit.to_string())
    );
    assert!(!fixture.directory.path().join("called").exists());
    let result = fixture.call(json!({"bytes":1024 * 1024})).await?;
    assert_eq!(result["content"], json!([]));
    assert!(
        result["padding"]
            .as_str()
            .is_some_and(|value| value.len() > 1_048_000)
    );
    let error = fixture
        .call(json!({"bytes":1024 * 1024 + 1}))
        .await
        .err()
        .ok_or("oversized response accepted")?;
    assert_eq!(error.effects(), Effects::Unknown);
    assert!(
        matches!(error, CapabilityError::Tool { message, .. } if message == McpError::Limit.to_string())
    );
    fixture.manager.shutdown().await?;
    fixture.assert_reaped()?;
    assert_eq!(
        fixture
            .traffic()?
            .iter()
            .filter(|value| value["method"] == "tools/call")
            .count(),
        2
    );
    Ok(())
}

#[tokio::test]
async fn stdio_cancellation_bounds_pending_work_and_blocked_pipes() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new("wait", "token")?;
    fixture.manager.connect("peer").await?;
    let host = fixture.host();
    let binding = fixture.binding()?;
    let cancellation = CancellationToken::new();
    let mut calls = Vec::new();
    for index in 0..4 {
        let host = host.clone();
        let binding = binding.clone();
        let cancellation = cancellation.clone();
        calls.push(tokio::spawn(async move {
            host.call(&binding, json!({"index":index}), limits(), cancellation)
                .await
        }));
    }
    wait_for(&fixture.directory.path().join("called")).await?;
    assert!(matches!(
        fixture.call(json!({"fifth":true})).await,
        Err(CapabilityError::PendingLimit)
    ));
    cancellation.cancel();
    for call in calls {
        assert!(matches!(call.await?, Err(CapabilityError::Cancelled)));
    }
    fixture.manager.shutdown().await?;
    fixture.assert_reaped()?;
    std::fs::write(fixture.directory.path().join("release"), "continue")?;
    assert!(!fixture.directory.path().join("effect").exists());

    let fixture = Fixture::new("blocked-input", "token")?;
    fixture.manager.connect("peer").await?;
    wait_for(&fixture.directory.path().join("blocked")).await?;
    let host = fixture.host();
    let binding = fixture.binding()?;
    let error = host
        .call(
            &binding,
            json!({"large":"x".repeat(900_000)}),
            WorkLimits {
                deadline: tokio::time::Instant::now() + Duration::from_millis(150),
                output_bytes: 16384,
            },
            CancellationToken::new(),
        )
        .await
        .err()
        .ok_or("blocked pipe completed")?;
    assert!(matches!(error, CapabilityError::Deadline));
    assert_eq!(error.effects(), Effects::Unknown);
    fixture.manager.shutdown().await?;
    fixture.assert_reaped()?;
    Ok(())
}

#[tokio::test]
async fn stdio_grant_replacement_and_shutdown_revoke_functions_but_allow_reuse()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new("healthy", "token")?;
    fixture.manager.connect("peer").await?;
    let old_pid = fixture.pid()?;
    let old = fixture.binding()?;
    let host = fixture.host();
    fixture.manager.configure(BTreeMap::from([(
        "native".into(),
        Server::new("https://example.com/mcp", None)?,
    )]))?;
    fixture.call(json!({"native":"preserved"})).await?;
    assert_eq!(fixture.pid()?, old_pid);
    assert!(matches!(
        fixture.manager.configure(BTreeMap::from([(
            "peer".into(),
            Server::new("https://example.com/mcp", None)?
        )])),
        Err(McpError::Configuration)
    ));
    let too_many = (0..16)
        .map(|index| {
            Ok((
                format!("http-{index}"),
                RuntimeGrant::Http(HttpGrant::new("https://example.com/mcp", BTreeMap::new())?),
            ))
        })
        .collect::<Result<_, McpError>>()?;
    assert!(matches!(
        fixture.manager.configure_runtime_grants(too_many),
        Err(McpError::Configuration)
    ));
    fixture.call(json!({"atomic":true})).await?;
    assert_eq!(fixture.binding()?, old);
    fixture.manager.configure_runtime_grants(BTreeMap::from([(
        "peer".into(),
        RuntimeGrant::Stdio(fixture.grant.clone()),
    )]))?;
    assert!(
        host.call(&old, json!({}), limits(), CancellationToken::new())
            .await
            .is_err()
    );
    fixture.manager.connect("peer").await?;
    assert_reaped(old_pid)?;
    let current_pid = fixture.pid()?;
    assert_ne!(current_pid, old_pid);
    fixture.call(json!({"replacement":true})).await?;
    let current = fixture.binding()?;
    fixture.manager.request_shutdown()?;
    assert!(fixture.manager.connect("peer").await.is_err());
    assert!(fixture.manager.configure_runtime(BTreeMap::new()).is_err());
    fixture.manager.shutdown().await?;
    fixture.assert_reaped()?;
    fixture.manager.connect("peer").await?;
    assert!(
        host.call(&current, json!({}), limits(), CancellationToken::new())
            .await
            .is_err()
    );
    fixture.call(json!({"reused":true})).await?;
    let reused_pid = fixture.pid()?;
    fixture.manager.configure_runtime(BTreeMap::new())?;
    fixture.manager.shutdown().await?;
    assert_reaped(reused_pid)?;
    Ok(())
}

#[tokio::test]
async fn stdio_settlement_keeps_admission_closed_until_the_session_resumes()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new("healthy", "token")?;
    fixture.manager.connect("peer").await?;
    let old = fixture.binding()?;
    fixture.manager.request_shutdown()?;
    assert!(fixture.manager.resume().is_err());
    fixture
        .manager
        .settle(tokio::time::Instant::now() + Duration::from_secs(1))
        .await?;
    fixture.assert_reaped()?;
    assert!(fixture.manager.connect("peer").await.is_err());
    assert!(fixture.manager.configure_runtime(BTreeMap::new()).is_err());
    fixture.manager.resume()?;
    assert!(fixture.host().bindings().is_empty());
    fixture.manager.connect("peer").await?;
    assert_ne!(fixture.binding()?, old);
    fixture.call(json!({"after-stop":true})).await?;
    fixture.manager.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stdio_interrupted_setup_and_last_owner_drop_keep_cleanup_owned()
-> Result<(), Box<dyn Error>> {
    for revoke in [false, true] {
        let fixture = Fixture::new("block-init", "token")?;
        let manager = fixture.manager.clone();
        let connecting = tokio::spawn(async move { manager.connect("peer").await });
        wait_for(&fixture.directory.path().join("blocked")).await?;
        let replacement = if revoke {
            let replacement = Fixture::new("healthy", "replacement-token")?;
            fixture.manager.configure_runtime_grants(BTreeMap::from([(
                "peer".into(),
                RuntimeGrant::Stdio(replacement.grant.clone()),
            )]))?;
            fixture.manager.connect("peer").await?;
            assert!(connecting.await?.is_err());
            fixture.assert_reaped()?;
            assert_eq!(
                fixture.call(json!({})).await?["structuredContent"]["directory"],
                json!(replacement.directory.path().canonicalize()?)
            );
            Some(replacement)
        } else {
            connecting.abort();
            assert!(connecting.await.is_err_and(|error| error.is_cancelled()));
            None
        };
        fixture.manager.shutdown().await?;
        fixture.assert_reaped()?;
        if let Some(replacement) = replacement {
            replacement.assert_reaped()?;
        }
        assert!(
            fixture
                .traffic()?
                .iter()
                .all(|value| value["method"] == "initialize")
        );
    }
    let fixture = Fixture::new("healthy", "token")?;
    fixture.manager.connect("peer").await?;
    let process = fixture.pid()?;
    drop(fixture.manager);
    tokio::time::timeout(Duration::from_secs(3), async {
        while test_kill_process(process).is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_reaped(process)?;
    Ok(())
}

#[tokio::test]
async fn stdio_session_failure_and_close_settle_reusable_manager() -> Result<(), Box<dyn Error>> {
    if std::env::var_os("MCP_SESSION_DRIVER").is_none() {
        let home = tempfile::tempdir()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "stdio_session_failure_and_close_settle_reusable_manager",
                "--nocapture",
            ])
            .env("MCP_SESSION_DRIVER", "1")
            .env("HOME", home.path())
            .output_bounded()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let Ok(body) = request.body_json::<Value>() else {
                return wiremock::ResponseTemplate::new(400);
            };
            let feedback = body["messages"].as_array().and_then(|messages| messages.iter()
                .find(|message| message["role"] == "tool"));
            let (delta, reason) = if let Some(feedback) = feedback {
                (json!({"content":feedback["content"]}), "stop")
            } else {
                (json!({"tool_calls":[{"index":0,"id":"fixture-call","type":"function","function":{
                    "name":"exec","arguments":json!({"code":"var result = await mcp.peer['other-tool']({input:'session-λ'}); print(result.structuredContent.arguments.input);"}).to_string()
                }}]}), "tool_calls")
            };
            let chunk = json!({"id":"fixture","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
            let finish = json!({"id":"fixture","choices":[{"index":0,"delta":{},"finish_reason":reason}]});
            let usage = json!({"id":"fixture","choices":[],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}});
            wiremock::ResponseTemplate::new(200)
                .set_body_raw(format!("data: {chunk}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n"), "text/event-stream")
        })
        .mount(&server)
        .await;
    let home = PathBuf::from(std::env::var("HOME")?);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
    std::fs::create_dir_all(home.join(".config/cocoa"))?;
    std::fs::write(
        home.join(".config/cocoa/config.json"),
        serde_json::to_vec(&json!({
            "providers":{"ollama":{"endpoint":format!("{}/v1/chat/completions",server.uri())}},
            "aliases":{"fixture":[{"provider":"ollama","model":"fixture"}]},
            "default_alias":"fixture"
        }))?,
    )?;
    let database =
        cocoa::persistence::SessionDatabase::open(&home.join("sessions.sqlite3")).await?;
    for early in [true, false] {
        let fixture = Fixture::new("healthy", "token")?;
        fixture.manager.connect("peer").await?;
        let mut configuration = config::load(None)?;
        configuration.candidates.clear();
        if early {
            configuration.aliases.clear();
        }
        let attachment = database.create_session(fixture.directory.path()).await?;
        assert!(
            session::Session::new(configuration, attachment, Some(fixture.manager.clone()))
                .await
                .is_err()
        );
        fixture.assert_reaped()?;
        fixture.manager.connect("peer").await?;
        fixture.call(json!({"after-failure":true})).await?;
        fixture.manager.shutdown().await?;
        fixture.assert_reaped()?;
    }
    let fixture = Fixture::new("healthy", "token")?;
    for _ in 0..2 {
        let attachment = database.create_session(fixture.directory.path()).await?;
        let mut session = session::Session::new(
            config::load(None)?,
            attachment,
            Some(fixture.manager.clone()),
        )
        .await?;
        assert_eq!(session.mcp.servers()?[0].tools.len(), 2);
        let output = session
            .engine
            .run(
                cocoa_core::engine::RunRequest {
                    input: "call the stdio tool".into(),
                },
                CancellationToken::new(),
            )
            .await?;
        assert!(output.answer.contains("session-λ"), "{}", output.answer);
        assert_eq!(
            fixture.traffic()?.last().ok_or("missing tool call")?["params"],
            json!({"name":"other-tool","arguments":{"input":"session-λ"}})
        );
        session.close().await?;
        fixture.assert_reaped()?;
        assert!(fixture.host().bindings().is_empty());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stdio_unconfirmed_group_cleanup_stays_owned_and_blocks_reuse() -> Result<(), Box<dyn Error>>
{
    if std::env::var_os("MCP_REAPER_DRIVER").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "stdio_unconfirmed_group_cleanup_stays_owned_and_blocks_reuse",
                "--nocapture",
            ])
            .env("MCP_REAPER_DRIVER", "1")
            .output_bounded()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    // Delaying the adopted orphan's reaping pins its group and deterministically
    // exercises unconfirmed cleanup, without mocking the process owner.
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
    let fixture = Fixture::new("descendant-exit", "token")?;
    fixture.manager.connect("peer").await?;
    let error = fixture
        .call(json!({"mutation":true}))
        .await
        .err()
        .ok_or("exited peer succeeded")?;
    assert_eq!(error.effects(), Effects::Unknown);
    let descendant: i32 =
        std::fs::read_to_string(fixture.directory.path().join("descendant-pid"))?.parse()?;
    let descendant = Pid::from_raw(descendant).ok_or("descendant PID")?;
    let started = tokio::time::Instant::now();
    assert!(matches!(
        fixture.manager.logout("peer").await,
        Err(McpError::Cleanup)
    ));
    assert!(started.elapsed() < Duration::from_secs(3));
    fixture.assert_reaped()?;
    assert!(fixture.manager.connect("peer").await.is_err());
    assert!(fixture.manager.configure_runtime(BTreeMap::new()).is_err());
    assert!(matches!(
        fixture.manager.shutdown().await,
        Err(McpError::Cleanup)
    ));
    let status = waitid(
        WaitId::Pid(descendant),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
    )?
    .ok_or("group member was not killed")?;
    assert!(status.killed());
    fixture.manager.shutdown().await?;
    assert_reaped(descendant)?;
    fixture.manager.connect("peer").await?;
    fixture.manager.shutdown().await?;
    fixture.assert_reaped()?;
    Ok(())
}

struct Fixture {
    manager: McpManager,
    directory: tempfile::TempDir,
    grant: StdioGrant,
}

impl Fixture {
    fn new(mode: &str, token: &str) -> Result<Self, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let grant = StdioGrant::new(
            executable()?,
            vec![mode.into(), "$(touch shell-was-used); * 'quoted'".into()],
            directory.path().into(),
            BTreeMap::from([("FIXTURE_TOKEN".into(), token.into())]),
        )?;
        let manager = McpManager::new(directory.path().join("credentials"))?;
        manager.configure_runtime_grants(BTreeMap::from([(
            "peer".into(),
            RuntimeGrant::Stdio(grant.clone()),
        )]))?;
        Ok(Self {
            manager,
            directory,
            grant,
        })
    }

    fn host(&self) -> Arc<dyn CapabilityHost> {
        self.manager.bind(Arc::new(Empty))
    }

    fn binding(&self) -> Result<String, Box<dyn Error>> {
        self.host()
            .bindings()
            .into_iter()
            .find(|binding| binding.path == ["mcp", "peer", "echo"])
            .map(|binding| binding.name)
            .ok_or_else(|| "missing binding".into())
    }

    async fn call(&self, arguments: Value) -> Result<Value, CapabilityError> {
        self.host()
            .call(
                &self.binding().map_err(|_| CapabilityError::Rejected {
                    message: "missing binding".into(),
                })?,
                arguments,
                limits(),
                CancellationToken::new(),
            )
            .await
    }

    fn pid(&self) -> Result<Pid, Box<dyn Error>> {
        let pid: i32 = std::fs::read_to_string(self.directory.path().join("pid"))?.parse()?;
        Pid::from_raw(pid).ok_or_else(|| "missing pid".into())
    }

    fn assert_reaped(&self) -> Result<(), Box<dyn Error>> {
        assert_reaped(self.pid()?)
    }

    fn traffic(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        Ok(
            std::fs::read_to_string(self.directory.path().join("traffic.jsonl"))?
                .lines()
                .map(serde_json::from_str)
                .collect::<Result<_, _>>()?,
        )
    }
}

struct Empty;

#[async_trait]
impl CapabilityHost for Empty {
    fn descriptions(&self) -> Vec<CapabilityDescription> {
        Vec::new()
    }
    async fn call(
        &self,
        _: &str,
        _: Value,
        _: WorkLimits,
        _: CancellationToken,
    ) -> Result<Value, CapabilityError> {
        Err(CapabilityError::Rejected {
            message: "not granted".into(),
        })
    }
}

fn executable() -> Result<PathBuf, Box<dyn Error>> {
    Ok(std::env::current_exe()?
        .parent()
        .and_then(Path::parent)
        .ok_or("test binary path")?
        .join("examples/mcp_fixture"))
}

fn limits() -> WorkLimits {
    WorkLimits {
        output_bytes: 16384,
        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
    }
}

async fn wait_for(path: &Path) -> Result<(), Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

fn assert_reaped(process: Pid) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        test_kill_process(process),
        Err(rustix::io::Errno::SRCH),
        "process is still present"
    );
    assert!(
        matches!(
            waitid(
                WaitId::Pid(process),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG
            ),
            Err(rustix::io::Errno::CHILD)
        ),
        "direct child was not reaped by its owner"
    );
    Ok(())
}
