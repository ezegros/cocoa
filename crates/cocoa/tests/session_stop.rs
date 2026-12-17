//! Session-wide Stop through real providers, QuickJS, durable history and Unix workers.

#[path = "support/process.rs"]
mod process;

use cocoa::{
    config,
    mcp::{McpManager, RuntimeGrant, StdioGrant},
    persistence::{AgentOutcome, ExportLimits, SessionAttachment, SessionDatabase},
    session::{ReusableSession, Session, SessionRunError, StopError},
};
use cocoa_core::{
    engine::{RunError, RunRequest},
    store::RecordKind,
};
use process::CommandExt;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::Instant;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

type TestResult = Result<(), Box<dyn Error>>;

#[tokio::test]
async fn stop_settles_root_active_child_and_finished_child_commands_and_isolates_sessions()
-> TestResult {
    if isolated("stop_settles_root_active_child_and_finished_child_commands_and_isolates_sessions")?
    {
        return Ok(());
    }
    let server = provider().await;
    let fixture = Fixture::new(&server, 1000, None).await?;
    let other = Fixture::new(&server, 1000, None).await?;
    let finished_code = format!(
        "var command = await cocoa.run({}); var snapshot; for (var i=0;i<100;i++) {{ snapshot=await cocoa.wait(command,{{timeout_ms:10}}); if(snapshot.stdout.truncated) break; }} print(snapshot);",
        json!({"command":blocked_command("finished", true)})
    );
    let running_code = format!(
        "var command = await cocoa.run({}); await cocoa.wait(command);",
        json!({"command":blocked_command("child", false)})
    );
    let code = format!(
        "var file = await cocoa.read({{path:'committed'}}); await cocoa.write({{file:file.file,content:'kept'}}); var finished=await cocoa.spawn({}); var retained=await cocoa.wait({{finished}}); var child=await cocoa.spawn({}); var command=await cocoa.run({}); await cocoa.wait(command);",
        json!({"name":"finished","prompt":prompt(&finished_code)}),
        json!({"name":"child","prompt":prompt(&running_code)}),
        json!({"command":blocked_command("root", false)})
    );
    let control = fixture.session.stop_control();
    let mut first = Box::pin(fixture.session.run(request(&code)));
    let second_code = format!(
        "var command = await cocoa.run({}); print(await cocoa.wait(command));",
        json!({"command":blocked_command("other", false)})
    );
    let mut second = Box::pin(other.session.run(request(&second_code)));
    let ready = async {
        for name in ["root", "child", "finished"] {
            wait_for(&fixture.directory.path().join(format!("{name}.ready"))).await?;
        }
        wait_for(&other.directory.path().join("other.ready")).await
    };
    tokio::select! {
        result = &mut first => return Err(format!("first completed before barrier: {result:?}").into()),
        result = &mut second => return Err(format!("second completed before barrier: {result:?}").into()),
        result = ready => result?,
    }
    assert!(matches!(
        fixture.session.run(request("print('overlap')")).await,
        Err(SessionRunError::Admission(StopError::Busy))
    ));
    let (stop, repeated) = tokio::join!(control.stop(), control.stop());
    stop?;
    repeated?;
    assert!(matches!(
        (&mut first).await,
        Err(SessionRunError::Run(
            RunError::Cancelled | RunError::TurnCancelled { .. }
        ))
    ));
    for name in ["root", "child", "finished"] {
        assert_dead(&fixture.directory.path().join(format!("{name}.ready")))?;
        fs::write(
            fixture.directory.path().join(format!("{name}.release")),
            "go",
        )?;
        assert!(
            !fixture
                .directory
                .path()
                .join(format!("{name}.effect"))
                .exists()
        );
    }
    assert_eq!(
        fs::read_to_string(fixture.directory.path().join("committed"))?,
        "kept"
    );
    assert!(!other.directory.path().join("other.effect").exists());
    fs::write(other.directory.path().join("other.release"), "go")?;
    assert!((&mut second).await?.answer.contains("exited"));
    assert_eq!(
        fs::read_to_string(other.directory.path().join("other.effect"))?,
        "effect"
    );
    let export = fixture
        .attachment
        .export_run(ExportLimits::default())
        .await?;
    let finished = export
        .agents
        .iter()
        .find(|agent| agent.name == "finished")
        .ok_or("finished child")?;
    let Some(AgentOutcome::Completed { value }) = &finished.outcome else {
        return Err("completed child lost its outcome".into());
    };
    assert_eq!(value["status"], "completed");
    let child = export
        .agents
        .iter()
        .find(|agent| agent.name == "child")
        .ok_or("active child")?;
    let Some(AgentOutcome::Completed { value }) = &child.outcome else {
        return Err("cancelled child missing outcome".into());
    };
    assert_eq!(value["status"], "cancelled");
    let Some(AgentOutcome::Completed { value }) = &finished.outcome else {
        return Err("completed child lost its outcome".into());
    };
    let answer = value["answer"].as_str().ok_or("finished child answer")?;
    let feedback: Value = serde_json::from_str(answer.lines().next().ok_or("child feedback")?)?;
    assert_eq!(feedback["status"], "completed", "{answer}");
    let path = feedback["printed"][0]["stdout"]["output_path"]
        .as_str()
        .ok_or("finished child must retain paged output")?;
    assert_eq!(fs::read_to_string(path)?, "evidence-finished\n".repeat(220));
    let later = fixture
        .session
        .run(request(
            "print(await cocoa.read({path:'committed'})); print('next-prompt');",
        ))
        .await?;
    assert!(
        later.answer.contains("kept") && later.answer.contains("next-prompt"),
        "{}",
        later.answer
    );
    control.stop().await?;
    drop(first);
    drop(second);
    fixture.session.close().await?;
    other.session.close().await?;
    Ok(())
}

#[tokio::test]
async fn idle_stop_preserves_committed_success_and_retained_command_evidence() -> TestResult {
    if isolated("idle_stop_preserves_committed_success_and_retained_command_evidence")? {
        return Ok(());
    }
    let server = provider().await;
    let fixture = Fixture::new(&server, 1000, None).await?;
    let control = fixture.session.stop_control();
    control.stop().await?;
    let code = format!(
        "var command = await cocoa.run({}); print('committed-success');",
        json!({"command":blocked_command("idle", false)})
    );
    let success = fixture.session.run(request(&code)).await?;
    assert!(success.answer.contains("committed-success"));
    wait_for(&fixture.directory.path().join("idle.ready")).await?;
    let before = fixture
        .attachment
        .export_run(ExportLimits::default())
        .await?;
    control.stop().await?;
    control.stop().await?;
    assert_dead(&fixture.directory.path().join("idle.ready"))?;
    let after = fixture
        .attachment
        .export_run(ExportLimits::default())
        .await?;
    assert_eq!(
        serde_json::to_value(&before.histories)?,
        serde_json::to_value(&after.histories)?
    );
    assert!(
        after
            .histories
            .values()
            .flat_map(|history| &history.records)
            .any(|record| matches!(
                &record.record.kind,
                RecordKind::InvocationFinished {
                    outcome: cocoa_core::store::InvocationOutcome::Completed
                }
            ))
    );
    let later = fixture
        .session
        .run(request(
            "print(await cocoa.wait(command)); print('reused');",
        ))
        .await?;
    assert!(
        later.answer.contains("signalled") && later.answer.contains("reused"),
        "{}",
        later.answer
    );
    let mut stopping = Box::pin(control.stop());
    std::future::poll_fn(|context| {
        assert!(stopping.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let mut closing = Box::pin(fixture.session.close());
    std::future::poll_fn(|context| {
        assert!(closing.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(control.stop().await, Err(StopError::Closed));
    stopping.await?;
    closing.await?;
    assert_eq!(control.stop().await, Err(StopError::Closed));
    Ok(())
}

#[tokio::test]
async fn stop_owns_local_mcp_calls_and_reconnects_only_explicitly() -> TestResult {
    if isolated("stop_owns_local_mcp_calls_and_reconnects_only_explicitly")? {
        return Ok(());
    }
    let server = provider().await;
    let fixture = Fixture::new(&server, 1000, Some("wait")).await?;
    let control = fixture.session.stop_control();
    let mut run = Box::pin(
        fixture
            .session
            .run(request("print(await mcp.peer.echo({mutation:true}));")),
    );
    let called = fixture.directory.path().join("mcp/called");
    tokio::select! {
        result = &mut run => return Err(format!("MCP finished before barrier: {result:?}").into()),
        result = wait_for(&called) => result?,
    }
    control.stop().await?;
    assert!(matches!(
        (&mut run).await,
        Err(SessionRunError::Run(
            RunError::Cancelled | RunError::TurnCancelled { .. }
        ))
    ));
    assert_dead(&fixture.directory.path().join("mcp/pid"))?;
    fs::write(fixture.directory.path().join("mcp/release"), "go")?;
    assert!(!fixture.directory.path().join("mcp/effect").exists());
    assert!(fixture.manager.servers()?[0].tools.is_empty());
    fixture.manager.connect("peer").await?;
    let later = fixture
        .session
        .run(request("print(await mcp.peer.echo({afterStop:true}));"))
        .await?;
    assert!(later.answer.contains("afterStop"), "{}", later.answer);
    drop(run);
    fixture.session.close().await?;
    Ok(())
}

#[tokio::test]
async fn stop_deadline_faults_reuse_and_keeps_cleanup_owned() -> TestResult {
    if isolated("stop_deadline_faults_reuse_and_keeps_cleanup_owned")? {
        return Ok(());
    }
    let server = provider().await;
    let fixture = Fixture::new(&server, 15, None).await?;
    let code = format!(
        "var command=await cocoa.run({}); print('accepted');",
        json!({"command":blocked_command("held", false)})
    );
    fixture.session.run(request(&code)).await?;
    wait_for(&fixture.directory.path().join("held.ready")).await?;
    let group: i32 = fs::read_to_string(fixture.directory.path().join("held.ready"))?.parse()?;
    let mut held = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(group)
        .spawn()?;
    let control = fixture.session.stop_control();
    let before = Instant::now();
    let mut stopping = Box::pin(control.stop());
    std::future::poll_fn(|context| {
        assert!(stopping.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(matches!(
        fixture.session.run(request("print('during-stop')")).await,
        Err(SessionRunError::Admission(StopError::Busy))
    ));
    assert_eq!(stopping.await, Err(StopError::Unsettled));
    assert!(
        before.elapsed() < Duration::from_millis(200),
        "one shared 30ms budget, not per-owner budgets"
    );
    assert!(matches!(
        fixture.session.run(request("print('forbidden')")).await,
        Err(SessionRunError::Admission(StopError::Faulted))
    ));
    assert!(!held.wait()?.success());
    assert_eq!(control.stop().await, Err(StopError::Unsettled));
    let closed = fixture.session.close().await;
    assert!(closed.is_err());
    assert_dead(&fixture.directory.path().join("held.ready"))?;
    assert!(!fixture.directory.path().join("held.effect").exists());
    Ok(())
}

#[tokio::test]
async fn failed_root_cannot_be_reused_but_stop_still_cleans_up_retained_work() -> TestResult {
    if isolated("failed_root_cannot_be_reused_but_stop_still_cleans_up_retained_work")? {
        return Ok(());
    }
    let server = provider().await;
    let fixture = Fixture::new(&server, 1000, None).await?;
    let code = format!(
        "var command=await cocoa.run({}); print('accepted');",
        json!({"command":blocked_command("failed", false)})
    );
    fixture.session.run(request(&code)).await?;
    wait_for(&fixture.directory.path().join("failed.ready")).await?;
    assert!(matches!(
        fixture.session.run(request("FAIL_PROVIDER")).await,
        Err(SessionRunError::Run(RunError::Model(_)))
    ));
    assert!(matches!(
        fixture.session.run(request("print('forbidden')")).await,
        Err(SessionRunError::Admission(StopError::Faulted))
    ));
    assert_eq!(
        fixture.session.stop_control().stop().await,
        Err(StopError::Unsettled)
    );
    assert_dead(&fixture.directory.path().join("failed.ready"))?;
    assert!(!fixture.directory.path().join("failed.effect").exists());
    assert!(fixture.session.close().await.is_err());
    Ok(())
}

#[tokio::test]
async fn dropping_a_prompt_wait_keeps_the_root_owned_until_stop() -> TestResult {
    if isolated("dropping_a_prompt_wait_keeps_the_root_owned_until_stop")? {
        return Ok(());
    }
    let server = provider().await;
    let fixture = Fixture::new(&server, 1000, None).await?;
    let code = format!(
        "var command=await cocoa.run({}); await cocoa.wait(command);",
        json!({"command":blocked_command("dropped", false)})
    );
    let mut run = Box::pin(fixture.session.run(request(&code)));
    let ready = fixture.directory.path().join("dropped.ready");
    tokio::select! {
        result = &mut run => return Err(format!("root finished before barrier: {result:?}").into()),
        result = wait_for(&ready) => result?,
    }
    drop(run);
    let control = fixture.session.stop_control();
    let mut stopping = Box::pin(control.stop());
    std::future::poll_fn(|context| {
        assert!(stopping.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(stopping);
    control.stop().await?;
    assert_dead(&fixture.directory.path().join("dropped.ready"))?;
    assert!(
        fixture
            .session
            .run(request("print('after-dropped-wait')"))
            .await?
            .answer
            .contains("after-dropped-wait")
    );
    fixture.session.close().await?;
    Ok(())
}

struct Fixture {
    directory: tempfile::TempDir,
    attachment: SessionAttachment,
    session: ReusableSession,
    manager: McpManager,
}

impl Fixture {
    async fn new(
        server: &MockServer,
        cleanup_ms: u64,
        mcp: Option<&str>,
    ) -> Result<Self, Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let home = PathBuf::from(std::env::var("HOME")?);
        fs::create_dir_all(home.join(".config/cocoa"))?;
        fs::write(
            home.join(".config/cocoa/config.json"),
            serde_json::to_vec(&json!({
                "providers":{"ollama":{"endpoint":format!("{}/v1/chat/completions",server.uri())}},
                "aliases":{"fixture":[{"provider":"ollama","model":"fixture"}]}, "default_alias":"fixture"
            }))?,
        )?;
        let mut configuration = config::load(None)?;
        let mut limits = configuration.engine.limits();
        limits.settlement_timeout = Duration::from_millis(cleanup_ms);
        limits.shutdown_timeout = Duration::from_millis(cleanup_ms);
        let compaction = configuration.engine.compaction().ok_or("compaction")?;
        configuration.engine =
            cocoa_core::engine::EngineSettings::new(limits)?.with_compaction(compaction)?;
        let database = SessionDatabase::open(&directory.path().join("sessions.sqlite3")).await?;
        let attachment = database.create_session(directory.path()).await?;
        let manager = McpManager::new(directory.path().join("credentials"))?;
        if let Some(mode) = mcp {
            let path = directory.path().join("mcp");
            fs::create_dir(&path)?;
            let executable = std::env::current_exe()?
                .parent()
                .and_then(Path::parent)
                .ok_or("test binary path")?
                .join("examples/mcp_fixture");
            manager.configure_runtime_grants(BTreeMap::from([(
                "peer".into(),
                RuntimeGrant::Stdio(StdioGrant::new(
                    executable,
                    vec![mode.into()],
                    path,
                    BTreeMap::new(),
                )?),
            )]))?;
        }
        let session = Session::new(configuration, attachment.clone(), Some(manager.clone()))
            .await?
            .into_reusable();
        Ok(Self {
            directory,
            attachment,
            session,
            manager,
        })
    }
}

fn isolated(name: &str) -> Result<bool, Box<dyn Error>> {
    if std::env::var_os("SESSION_STOP_DRIVER").is_some() {
        return Ok(false);
    }
    let home = tempfile::tempdir()?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
        .env("SESSION_STOP_DRIVER", "1")
        .env("HOME", home.path())
        .output_bounded()?;
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(true)
}

async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(|request: &Request| {
        let Ok(body) = request.body_json::<Value>() else { return ResponseTemplate::new(400); };
        let Some(messages) = body["messages"].as_array() else { return ResponseTemplate::new(400); };
        let Some(index) = messages.iter().rposition(|message| message["role"] == "user") else { return ResponseTemplate::new(400); };
        let text = messages[index]["content"].as_str().unwrap_or("");
        let Some(code) = text.split_once("FIXTURE_CODE_START\n").and_then(|(_, rest)| rest.rsplit_once("\nFIXTURE_CODE_END").map(|(code, _)| code)) else { return ResponseTemplate::new(400); };
        if code == "FAIL_PROVIDER" { return ResponseTemplate::new(400); }
        let feedback = messages[index+1..].iter().rev().find(|message| message["role"] == "tool");
        let (delta, reason) = match feedback {
            Some(feedback) => (json!({"content":feedback["content"]}), "stop"),
            None => (json!({"tool_calls":[{"index":0,"id":"fixture-call","type":"function","function":{"name":"exec","arguments":json!({"code":code}).to_string()}}]}), "tool_calls"),
        };
        let chunk = json!({"id":"fixture","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        let finish = json!({"id":"fixture","choices":[{"index":0,"delta":{},"finish_reason":reason}]});
        let usage = json!({"id":"fixture","choices":[],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}});
        ResponseTemplate::new(200).set_body_raw(format!("data: {chunk}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n"), "text/event-stream")
    }).mount(&server).await;
    server
}

fn prompt(code: &str) -> String {
    format!("FIXTURE_CODE_START\n{code}\nFIXTURE_CODE_END")
}
fn request(code: &str) -> RunRequest {
    RunRequest {
        input: prompt(code).into(),
    }
}

fn blocked_command(name: &str, truncated: bool) -> String {
    let output = if truncated {
        format!("for ((i=0;i<220;i++)); do printf 'evidence-{name}\\n'; done;")
    } else {
        format!("printf evidence-{name};")
    };
    format!(
        "{output} printf '%s' $$ > {name}.ready; while ! test -e {name}.release; do sleep 0.005; done; printf effect > {name}.effect"
    )
}

async fn wait_for(path: &Path) -> TestResult {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

fn assert_dead(path: &Path) -> TestResult {
    let process: i32 = fs::read_to_string(path)?.parse()?;
    let process = rustix::process::Pid::from_raw(process).ok_or("pid")?;
    assert!(matches!(
        rustix::process::test_kill_process(process),
        Err(rustix::io::Errno::SRCH)
    ));
    Ok(())
}
