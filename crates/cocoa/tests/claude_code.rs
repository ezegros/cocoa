//! Native deferred batches through SQLite, QuickJS and a CLI subprocess.
//! For the compatibility test set COCOA_TEST_CLAUDE to the Linux 2.1.351 binary and run
//! `./scripts/test -p cocoa --test claude_code --run-ignored only`.

#[path = "support/process.rs"]
mod process;
#[path = "support/runtime.rs"]
mod runtime;

use std::{
    error::Error, fs, os::unix::fs::PermissionsExt, path::Path, process::Command, sync::Arc,
    time::Duration,
};

use cocoa::persistence::{SessionDatabase, SqliteStore};
use cocoa_core::{
    engine::{Engine, EngineAdapters, EngineSettings, RunError, RunOutput, RunRequest},
    execution::CellResponse,
    model::{InputCacheUsage, ModelAction, ModelError, Usage, UserInput},
    store::{FailureCause, RecordKind, Store, StoreError, StoreLimits},
};
use cocoa_llm::{ClaudeCode, ClaudeCodeOptions};
use cocoa_quickjs::QuickJsExecutor;
use cocoa_tools::{CodingCapabilities, ProjectEnvironment};
use process::CommandExt;
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "claude-sonnet-4-6";
const TOOL: &str = "mcp__cocoa__propose";
const CELL: &str = "var count = (typeof count === 'undefined' ? 0 : count) + 1; await cocoa.wait(await cocoa.run({command:'printf x >> effects'})); print(count);";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAABgAAAAYCAIAAABvFaqvAAAAH0lEQVR4nGOYsOA/VRDDqEGjBg28QQDmOen9H5urPgAAAABJRU5ErkJggg==";
const STEERING: &str = "Only report the difference.";
const ANSWER: &str = "The difference is one.";

#[tokio::test]
async fn deferred_batch_preserves_native_results_and_steering() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    scripted(home, &[Some(call()), None])?;
    round_trip(home, "Start", image_steering()?).await?;
    assert_batch_instructions(&fs::read_to_string(home.join("prompt-0"))?);
    let frames = fs::read_to_string(home.join("frames"))?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(frames.len(), 2);
    assert_ne!(frames[0]["uuid"], frames[1]["uuid"]);
    assert_eq!(
        frames[0]["message"]["content"],
        json!([{"type":"text","text":"Start"}])
    );
    assert_eq!(
        frames[1]["message"]["content"]
            .as_array()
            .ok_or("missing input")?
            .len(),
        3
    );
    assert_feedback(&frames[1]["message"]["content"])
}

#[tokio::test]
async fn a_call_id_cannot_be_reused_after_an_intervening_proposal() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let first = json!({"id":"toolu_first","name":TOOL,"input":{"cells":[CELL]}});
    let second = json!({"id":"toolu_second","name":TOOL,"input":{"cells":[CELL]}});
    let reused = json!({"id":"toolu_first","name":TOOL,"input":{"cells":["print(3);"]}});
    scripted(home, &[Some(first), Some(second), Some(reused), None])?;
    assert_rejected_duplicate(home, 2).await
}

#[tokio::test]
#[ignore = "requires the pinned Claude Code binary; uses a loopback Messages fixture"]
async fn installed_cli_cannot_repeat_a_committed_tool_call() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let first = json!({"id":"toolu_repeat","name":TOOL,"input":{"cells":[CELL]}});
    let server = installed_cli(home, &[Some(first.clone()), Some(first), None]).await?;
    assert_rejected_duplicate(home, 1).await?;
    let bodies = message_requests(&server).await?;
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[1]["messages"][2]["content"][0]["tool_use_id"],
        "toolu_repeat"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the pinned Claude Code binary; uses a loopback Messages fixture"]
async fn installed_cli_cannot_merge_decisions_across_steering() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let first = json!({"id":"toolu_first","name":TOOL,"input":{"cells":[CELL]}});
    let second = json!({"id":"toolu_second","name":TOOL,"input":{"cells":[CELL]}});
    let server = installed_cli(home, &[Some(first)]).await?;
    let mut repeated = events(1, Some(&second));
    repeated[0]["message"]["id"] = json!("msg_0");
    mount_message(&server, &repeated).await;
    mount_message(&server, &events(2, None)).await;
    assert_rejected_duplicate(home, 1).await?;
    let bodies = message_requests(&server).await?;
    assert_eq!(bodies.len(), 2);
    let content = &bodies[1]["messages"][2]["content"];
    assert_eq!(content[0]["tool_use_id"], "toolu_first");
    assert_eq!(content[1]["text"], STEERING);
    Ok(())
}

async fn assert_rejected_duplicate(home: &Path, accepted: usize) -> Result<(), Box<dyn Error>> {
    let Fixture {
        mut engine,
        environment,
        store,
    } = fixture(home, runtime::limits()).await?;
    let result = run_steered(&mut engine, home, "Start", STEERING.into()).await?;
    engine.shutdown().await?;
    environment.close().await?;
    assert_eq!(
        fs::read(home.join("project/effects"))?,
        vec![b'x'; accepted]
    );
    let records = store.load().await?.records;
    assert_eq!(
        records
            .iter()
            .filter(|stored| matches!(stored.record.kind, RecordKind::ModelCompleted { .. }))
            .count(),
        accepted
    );
    assert_eq!(
        records
            .iter()
            .filter(|stored| matches!(stored.record.kind, RecordKind::CellStarted { .. }))
            .count(),
        accepted
    );
    assert!(matches!(
        result,
        Err(RunError::Model(ModelError::Protocol { .. }))
    ));
    Ok(())
}

#[tokio::test]
async fn terminal_result_must_confirm_the_last_text_block() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    scripted(home, &[Some(call()), None])?;
    let path = home.join("reply-1");
    let frames = fs::read_to_string(&path)?;
    fs::write(
        path,
        frames.replace("\"result\":\"one.\"", "\"result\":\"ne.\""),
    )?;
    let Fixture {
        mut engine,
        environment,
        ..
    } = fixture(home, runtime::limits()).await?;
    let result = engine
        .run(
            RunRequest {
                input: "Start".into(),
            },
            CancellationToken::new(),
        )
        .await;
    engine.shutdown().await?;
    environment.close().await?;
    assert!(
        matches!(result, Err(RunError::Model(ModelError::Protocol { message })) if message == "unconfirmed Claude Code answer")
    );
    Ok(())
}

#[tokio::test]
async fn unsigned_thinking_prevents_a_later_proposal_from_executing() -> Result<(), Box<dyn Error>>
{
    let directory = runtime::private_directory()?;
    let home = directory.path();
    scripted(home, &[Some(call()), None])?;
    let path = home.join("reply-0");
    let frames = fs::read_to_string(&path)?;
    let unsigned: String = frames
        .split_inclusive('\n')
        .filter(|frame| !frame.contains("signature_delta"))
        .collect();
    fs::write(path, unsigned)?;
    assert_no_proposal(home).await
}

#[tokio::test]
async fn two_proposals_are_rejected_even_when_the_last_is_confirmed() -> Result<(), Box<dyn Error>>
{
    let directory = runtime::private_directory()?;
    let home = directory.path();
    scripted(home, &[Some(call()), None])?;
    let path = home.join("reply-0");
    let mut frames = fs::read_to_string(&path)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let start = frames
        .iter()
        .position(|frame| frame["event"]["content_block"]["type"] == "tool_use")
        .ok_or("missing tool block")?;
    let mut second = frames[start..start + 3].to_vec();
    for frame in &mut second {
        frame["event"]["index"] = json!(3);
    }
    frames[start]["event"]["content_block"]["id"] = json!("toolu_extra");
    frames.splice(start + 3..start + 3, second);
    fs::write(
        path,
        frames
            .iter()
            .map(|frame| format!("{frame}\n"))
            .collect::<String>(),
    )?;
    assert_no_proposal(home).await
}

async fn assert_no_proposal(home: &Path) -> Result<(), Box<dyn Error>> {
    let Fixture {
        mut engine,
        environment,
        store,
    } = fixture(home, runtime::limits()).await?;
    let result = engine
        .run(
            RunRequest {
                input: "Start".into(),
            },
            CancellationToken::new(),
        )
        .await;
    engine.shutdown().await?;
    environment.close().await?;
    assert!(matches!(
        result,
        Err(RunError::Model(ModelError::Protocol { .. }))
    ));
    assert!(!home.join("project/effects").exists());
    assert!(
        !store
            .load()
            .await?
            .records
            .iter()
            .any(|stored| matches!(stored.record.kind, RecordKind::ModelCompleted { .. }))
    );
    Ok(())
}

#[tokio::test]
async fn dependent_cells_commit_and_execute_in_proposal_order() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let codes = ["var total = 7; print(total);", "total *= 6; print(total);"];
    let proposal = json!({"id":"toolu_order","name":TOOL,"input":{"cells":codes}});
    scripted(home, &[Some(proposal), None])?;
    let Fixture {
        mut engine,
        environment,
        store,
    } = fixture(home, runtime::limits()).await?;
    let result = engine
        .run(
            RunRequest {
                input: "Calculate".into(),
            },
            CancellationToken::new(),
        )
        .await;
    engine.shutdown().await?;
    environment.close().await?;
    let snapshot = store.load().await?;
    let mut completed = Vec::new();
    for stored in &snapshot.records {
        match &stored.record.kind {
            RecordKind::ModelCompleted { response, .. } => {
                if let ModelAction::Execute { cells } = &response.action {
                    assert!(
                        cells.iter().map(|cell| cell.code.as_str()).eq(codes),
                        "unexpected order: {cells:?}"
                    );
                }
            }
            RecordKind::CellCompleted {
                cell,
                code,
                outcome: CellResponse::Completed { printed },
                ..
            } => {
                completed.push((*cell, code.as_str(), printed.as_slice()));
            }
            _ => {}
        }
    }
    assert_eq!(
        completed,
        [
            (0, codes[0], &[json!(7)][..]),
            (1, codes[1], &[json!(42)][..])
        ]
    );
    assert_eq!(result?.answer, ANSWER);
    Ok(())
}

#[tokio::test]
async fn rejected_proposal_commit_never_starts_a_cell() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    scripted(home, &[Some(call()), None])?;
    let Fixture {
        mut engine,
        environment,
        store,
    } = fixture(home, runtime::limits()).await?;
    let mut admin = SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(home.join("session.sqlite3")),
    )
    .await?;
    sqlx::raw_sql(
        "CREATE TRIGGER reject_proposal BEFORE INSERT ON records
         WHEN json_type(NEW.payload_json, '$.ModelCompleted.response.action.Execute') = 'object'
         BEGIN SELECT RAISE(ABORT, 'fixture proposal rejection'); END;",
    )
    .execute(&mut admin)
    .await?;
    let result = engine
        .run(
            RunRequest {
                input: "Start".into(),
            },
            CancellationToken::new(),
        )
        .await;
    engine.shutdown().await?;
    environment.close().await?;
    assert!(
        matches!(&result, Err(RunError::Store(StoreError::Backend { message })) if message.contains("fixture proposal rejection")),
        "{result:?}"
    );
    assert!(!home.join("project/effects").exists());
    assert_eq!(fs::read_to_string(home.join("frames"))?.lines().count(), 1);
    assert!(!store.load().await?.records.iter().any(|stored| matches!(
        stored.record.kind,
        RecordKind::ModelCompleted { .. }
            | RecordKind::CellStarted { .. }
            | RecordKind::CellCompleted { .. }
    )));
    Ok(())
}

#[tokio::test]
async fn mismatched_receipts_receive_no_feedback() -> Result<(), Box<dyn Error>> {
    for (field, replacement) in [
        ("/deferred_tool_use/id", json!("toolu_foreign")),
        ("/deferred_tool_use/input/cells/1", json!("print(9);")),
        ("/session_id", json!(scripted_session(0))),
    ] {
        let directory = runtime::private_directory()?;
        let home = directory.path();
        scripted(home, &[Some(call()), None])?;
        let path = home.join("receipt-1");
        let mut receipt: Value = serde_json::from_slice(&fs::read(&path)?)?;
        *receipt.pointer_mut(field).ok_or("missing receipt field")? = replacement;
        fs::write(path, format!("{receipt}\n"))?;
        let monitor = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        fs::write(
            home.join("monitor"),
            monitor.local_addr()?.port().to_string(),
        )?;
        let Fixture {
            mut engine,
            environment,
            store,
        } = fixture(home, runtime::limits()).await?;
        let result = engine
            .run(
                RunRequest {
                    input: "Start".into(),
                },
                CancellationToken::new(),
            )
            .await;
        engine.shutdown().await?;
        environment.close().await?;
        let mut captured = Vec::new();
        timeout(Duration::from_secs(3), async {
            let (stream, _) = monitor.accept().await?;
            stream.take(4096).read_to_end(&mut captured).await
        })
        .await??;
        assert_eq!(captured, b"EOF", "sent feedback despite invalid {field}");
        assert!(matches!(
            result,
            Err(RunError::Model(ModelError::Protocol { .. }))
        ));
        assert_eq!(fs::read(home.join("project/effects"))?, b"xx");
        let snapshot = store.load().await?;
        assert_eq!(
            snapshot
                .records
                .iter()
                .filter(|stored| matches!(stored.record.kind, RecordKind::ModelCompleted { .. }))
                .count(),
            1
        );
    }
    Ok(())
}

#[tokio::test]
async fn next_turn_receives_changed_and_deleted_scoped_rules() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let Fixture {
        mut engine,
        environment,
        ..
    } = fixture(home, runtime::limits()).await?;
    let source = home.join("project/src");
    fs::create_dir_all(source.join("nested"))?;
    fs::write(source.join("AGENTS.md"), "original rule")?;
    fs::write(source.join("nested/AGENTS.md"), "nested rule")?;
    let discover = json!({"id":"toolu_read","name":TOOL,"input":{"cells":["await cocoa.read({path:'src/nested/new.txt'});"]}});
    let replace = json!({"id":"toolu_replace","name":TOOL,"input":{"cells":[
        "await cocoa.wait(await cocoa.run({command:`printf 'intermediate rule' > src/AGENTS.md`})); await cocoa.read({path:'src/other.txt'});"
    ]}});
    let other = json!({"id":"toolu_other","name":TOOL,"input":{"cells":["print(42);"]}});
    let resume = json!({"id":"toolu_resume","name":TOOL,"input":{"cells":["print(43);"]}});
    scripted(
        home,
        &[
            Some(discover),
            Some(replace),
            Some(other),
            None,
            None,
            Some(resume),
            None,
        ],
    )?;
    engine
        .run(
            RunRequest {
                input: "Read".into(),
            },
            CancellationToken::new(),
        )
        .await?;
    let frames = fs::read_to_string(home.join("frames"))?;
    let discovery = frames.lines().nth(1).ok_or("missing discovery feedback")?;
    assert!(discovery.contains("original rule") && discovery.contains("nested rule"));
    let replacement = frames
        .lines()
        .nth(2)
        .ok_or("missing replacement feedback")?;
    assert!(replacement.contains("intermediate rule"));

    fs::write(source.join("AGENTS.md"), "updated rule")?;
    fs::remove_file(source.join("nested/AGENTS.md"))?;
    engine
        .run(
            RunRequest {
                input: "Continue".into(),
            },
            CancellationToken::new(),
        )
        .await?;
    fs::write(source.join("AGENTS.md"), "original rule")?;
    fs::write(source.join("nested/AGENTS.md"), "nested rule")?;
    engine
        .run(
            RunRequest {
                input: "Resume".into(),
            },
            CancellationToken::new(),
        )
        .await?;
    engine.shutdown().await?;
    environment.close().await?;
    let prompt = fs::read_to_string(home.join("prompt-4"))?;
    assert!(prompt.contains("updated rule"));
    assert!(prompt.contains("no longer apply"));
    assert!(!prompt.contains("original rule") && !prompt.contains("nested rule"));
    let restored = fs::read_to_string(home.join("prompt-5"))?;
    assert!(restored.contains("original rule"));
    assert!(restored.contains("nested rule"));
    assert!(!restored.contains("no longer apply"));
    let after_cell = fs::read_to_string(home.join("prompt-6"))?;
    assert!(after_cell.contains("original rule"));
    assert!(!after_cell.contains("intermediate rule"));
    let frames = fs::read_to_string(home.join("frames"))?;
    let next: Value = serde_json::from_str(frames.lines().nth(4).ok_or("missing next turn")?)?;
    assert_eq!(
        next["message"]["content"],
        json!([{"type":"text","text":"Continue"}])
    );
    Ok(())
}

#[tokio::test]
async fn partial_frame_bytes_extend_the_stall_window_but_silence_does_not()
-> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let mut limits = runtime::limits();
    limits.stall_timeout = Duration::from_secs(1);
    let Fixture {
        mut engine,
        environment,
        ..
    } = fixture(home, limits).await?;
    scripted(home, &[None, None])?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    fs::write(
        home.join("stream"),
        listener.local_addr()?.port().to_string(),
    )?;
    let active = async {
        let (mut stream, _) = timeout(Duration::from_secs(3), listener.accept()).await??;
        let mut ticks = tokio::time::interval(Duration::from_millis(200));
        for fragment in [
            b"{\"type\":".as_slice(),
            b"\"command",
            b"_lifecycle\"",
            b",\"id\":",
            b"\"part",
            b"ial",
            b"\"}",
            b"\n",
        ] {
            ticks.tick().await;
            stream.write_all(fragment).await?;
        }
        Ok::<_, Box<dyn Error>>(())
    };
    let (result, sent) = tokio::join!(
        engine.run(
            RunRequest {
                input: "Active".into()
            },
            CancellationToken::new()
        ),
        active
    );
    let result = result?;
    assert_eq!(result.answer, ANSWER);
    assert_eq!(result.usage, None, "the CLI omitted terminal usage");
    sent?;

    let silent = async {
        let (mut stream, _) = listener.accept().await?;
        stream.write_all(b"{").await?;
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).await?, 0);
        Ok::<_, std::io::Error>(())
    };
    let (result, closed) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            engine.run(
                RunRequest {
                    input: "Silent".into()
                },
                CancellationToken::new()
            ),
            silent
        )
    })
    .await?;
    closed?;
    assert!(matches!(
        result,
        Err(RunError::Deadline {
            cause: FailureCause::Stalled { .. }
        })
    ));
    engine.shutdown().await?;
    environment.close().await?;
    Ok(())
}

async fn mount_message(server: &MockServer, events: &[Value]) {
    let body: String = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap_or_default()
            )
        })
        .collect();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .up_to_n_times(1)
        .mount(server)
        .await;
}

async fn installed_cli(
    home: &Path,
    replies: &[Option<Value>],
) -> Result<MockServer, Box<dyn Error>> {
    let binary = fs::canonicalize(std::env::var("COCOA_TEST_CLAUDE")?)?;
    let version = Command::new(&binary)
        .env_clear()
        .env("HOME", home)
        .current_dir(home)
        .arg("--version")
        .output_bounded()?;
    assert!(version.status.success());
    assert_eq!(
        std::str::from_utf8(&version.stdout)?
            .split_whitespace()
            .next(),
        Some("2.1.351")
    );
    std::os::unix::fs::symlink(binary, home.join("installed"))?;
    let server = MockServer::start().await;
    for (index, proposal) in replies.iter().enumerate() {
        mount_message(&server, &events(index, proposal.as_ref())).await;
    }
    launcher(
        home,
        &format!(
            "export ANTHROPIC_API_KEY=fixture-only ANTHROPIC_BASE_URL={}\nexec ./installed \"$@\"",
            server.uri()
        ),
    )?;
    Ok(server)
}

async fn message_requests(server: &MockServer) -> Result<Vec<Value>, Box<dyn Error>> {
    let requests = server.received_requests().await.ok_or("missing requests")?;
    Ok(requests
        .iter()
        .filter(|request| request.url.path() == "/v1/messages")
        .map(wiremock::Request::body_json::<Value>)
        .collect::<Result<Vec<_>, _>>()?)
}

#[tokio::test]
#[ignore = "requires the pinned Claude Code binary; uses a loopback Messages fixture"]
async fn installed_cli_counts_only_reported_native_usage() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let server = installed_cli(home, &[]).await?;
    let Fixture {
        mut engine,
        environment,
        ..
    } = fixture(home, runtime::limits()).await?;
    let cases = [
        (None, None),
        (Some(json!({"input_tokens":24,"output_tokens":1})), None),
        (
            Some(json!({"input_tokens":24,"output_tokens":1})),
            Some(json!({"output_tokens":19})),
        ),
        (
            Some(json!({"input_tokens":8,"output_tokens":1,"cache_read_input_tokens":0})),
            Some(json!({"input_tokens":30,"output_tokens":7})),
        ),
        (
            Some(json!({"input_tokens":20,"output_tokens":1,"cache_creation_input_tokens":4})),
            Some(json!({"cache_creation_input_tokens":10,"output_tokens":9})),
        ),
    ];
    let mut observed = Vec::new();
    for (index, (start, end)) in cases.into_iter().enumerate() {
        let mut reply = events(index, None);
        for (kind, usage) in [("message_start", start), ("message_delta", end)] {
            let event = reply
                .iter_mut()
                .find(|event| event["type"] == kind)
                .ok_or("missing event")?;
            let target = if kind == "message_start" {
                &mut event["message"]
            } else {
                event
            };
            let fields = target.as_object_mut().ok_or("missing fields")?;
            fields.remove("usage");
            if let Some(usage) = usage {
                fields.insert("usage".into(), usage);
            }
        }
        mount_message(&server, &reply).await;
        let output = engine
            .run(
                RunRequest {
                    input: format!("Question {index}").into(),
                },
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(output.answer, ANSWER);
        observed.push(output.usage);
    }
    engine.shutdown().await?;
    environment.close().await?;
    assert_eq!(
        observed,
        [
            None,
            None,
            Some(Usage {
                input_tokens: 24,
                output_tokens: 19,
                input_cache: None
            }),
            Some(Usage {
                input_tokens: 30,
                output_tokens: 7,
                input_cache: Some(InputCacheUsage {
                    read_tokens: Some(0),
                    write_tokens: None
                })
            }),
            Some(Usage {
                input_tokens: 30,
                output_tokens: 9,
                input_cache: Some(InputCacheUsage {
                    read_tokens: None,
                    write_tokens: Some(10)
                })
            }),
        ]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the pinned Claude Code binary; uses a loopback Messages fixture"]
async fn installed_cli_delivers_the_deferred_result_to_messages() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let server = installed_cli(home, &[]).await?;
    let mut proposal = events(0, Some(&call()));
    let end = proposal.len() - 2;
    proposal.splice(end..end, [
        json!({"type":"content_block_start","index":3,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"Checking the difference."}}),
        json!({"type":"content_block_stop","index":3}),
    ]);
    mount_message(&server, &proposal).await;
    mount_message(&server, &events(1, None)).await;
    round_trip(home, "Start", image_steering()?).await?;
    let bodies = message_requests(&server).await?;
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0]["tools"].as_array().ok_or("missing tools")?.len(),
        1
    );
    assert_eq!(bodies[0]["tools"][0]["name"], TOOL);
    for body in &bodies {
        assert_batch_instructions(&body["system"].to_string());
    }
    let messages = bodies[1]["messages"].as_array().ok_or("missing history")?;
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    let blocks = messages[1]["content"]
        .as_array()
        .ok_or("missing proposal")?;
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[0]["signature"], "fixture-signature");
    assert_eq!(blocks[1]["type"], "redacted_thinking");
    assert_eq!(blocks[1]["data"], "fixture-redacted");
    // The pinned CLI moves trailing text before the tool on replay.
    assert_eq!(blocks[2]["text"], "Checking the difference.");
    assert_eq!(blocks[3]["type"], "tool_use");
    assert_eq!(blocks[3]["name"], TOOL);
    assert_eq!(blocks[3]["id"], "toolu_batch");
    assert_eq!(blocks[3]["input"], call()["input"]);
    assert_eq!(messages[2]["role"], "user");
    assert_feedback(&messages[2]["content"])?;
    let trace = fs::read_to_string(home.join("mcp.log"))?;
    assert!(trace.contains("tools/list"));
    assert!(!trace.contains("tools/call"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires the pinned Claude Code binary; uses a loopback Messages fixture"]
async fn installed_cli_sends_slash_input_and_steering_as_text() -> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let server = installed_cli(home, &[Some(call()), None]).await?;
    let input = "/help explain this command";
    round_trip(home, input, "/help".into()).await?;
    let bodies = message_requests(&server).await?;
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        let initial = body["messages"][0]["content"]
            .as_array()
            .ok_or("missing input")?;
        assert_eq!(initial.last().ok_or("empty input")?["text"], input);
    }
    let content = &bodies[1]["messages"][2]["content"];
    assert_eq!(content.as_array().ok_or("missing feedback")?.len(), 2);
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["tool_use_id"], "toolu_batch");
    assert_eq!(content[1]["text"], "/help");
    Ok(())
}

#[tokio::test]
#[ignore = "requires the pinned Claude Code binary; uses a loopback Messages fixture"]
async fn installed_cli_refreshes_scoped_rules_and_selected_skills_across_forks()
-> Result<(), Box<dyn Error>> {
    let directory = runtime::private_directory()?;
    let home = directory.path();
    let workspace = home.join("project");
    let skill = workspace.join(".agents/skills/review/SKILL.md");
    let code = format!(
        "await cocoa.load_skill({{id:{}}}); await cocoa.read({{path:'src/a'}});",
        serde_json::to_string(&skill)?
    );
    let proposal = json!({"id":"toolu_discover","name":TOOL,"input":{"cells":[code]}});
    let server = installed_cli(home, &[Some(proposal), None, None]).await?;
    let Fixture {
        mut engine,
        environment,
        ..
    } = fixture(home, runtime::limits()).await?;
    fs::create_dir_all(workspace.join("src"))?;
    fs::create_dir_all(skill.parent().ok_or("missing skill directory")?)?;
    for (input, version) in [("Discover", "original"), ("Continue", "updated")] {
        fs::write(
            workspace.join("src/AGENTS.md"),
            format!("{version} scoped rule"),
        )?;
        fs::write(
            &skill,
            format!("---\nname: review\ndescription: Review source\n---\n{version} skill body\n"),
        )?;
        let result = engine
            .run(
                RunRequest {
                    input: input.into(),
                },
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(result.answer, ANSWER);
    }
    engine.shutdown().await?;
    environment.close().await?;
    let bodies = message_requests(&server).await?;
    assert_eq!(bodies.len(), 3);
    let feedback = &bodies[1]["messages"][2]["content"][0];
    assert_eq!(feedback["type"], "tool_result");
    assert_eq!(feedback["tool_use_id"], "toolu_discover");
    let refreshed = bodies[2]["system"].to_string();
    for source in ["scoped rule", "skill body"] {
        let original = format!("original {source}");
        assert!(!bodies[0].to_string().contains(&original));
        assert!(
            feedback["content"]
                .as_str()
                .ok_or("missing feedback")?
                .contains(&original)
        );
        assert!(!refreshed.contains(&original));
        assert!(
            refreshed.contains(&format!("updated {source}")),
            "missing refreshed {source}"
        );
    }
    let history = bodies[2]["messages"]
        .as_array()
        .ok_or("missing fork history")?;
    assert_eq!(history.len(), 5);
    // Claude Code moves its cache marker to the latest input on each request.
    for field in ["type", "tool_use_id", "content", "is_error"] {
        assert_eq!(history[2]["content"][0][field], feedback[field]);
    }
    assert_eq!(history[4]["content"][0]["text"], "Continue");
    Ok(())
}

struct Fixture {
    engine: Engine,
    environment: Arc<ProjectEnvironment>,
    store: Arc<SqliteStore>,
}

async fn fixture(
    home: &Path,
    limits: cocoa_core::engine::Limits,
) -> Result<Fixture, Box<dyn Error>> {
    let workspace = home.join("project");
    fs::create_dir(&workspace)?;
    let database = SessionDatabase::open(&home.join("session.sqlite3")).await?;
    let session = database.create_session(&workspace).await?;
    let store = Arc::new(session.root_store(StoreLimits {
        record_bytes: limits.record_bytes,
    })?);
    let provider = ClaudeCode::new(ClaudeCodeOptions {
        executable: home.join("claude"),
        cocoa_executable: home.join("helper"),
        directory: home.into(),
        session_id: session.public_id().to_string(),
        model: MODEL.into(),
    })?;
    let environment = runtime::local_environment(workspace).await?;
    let engine = Engine::new(
        EngineSettings::new(limits)?,
        EngineAdapters {
            model: Arc::new(provider),
            executor: Box::new(QuickJsExecutor::new(runtime::quickjs_options()).await?),
            capabilities: Arc::new(CodingCapabilities::new(environment.clone())),
            context: environment.clone(),
            store: store.clone(),
        },
        None,
    );
    Ok(Fixture {
        engine,
        environment,
        store,
    })
}

fn image_steering() -> Result<UserInput, Box<dyn Error>> {
    Ok(UserInput::WithImages {
        text: STEERING.into(),
        images: vec![format!("data:image/png;base64,{PNG}").try_into()?],
    })
}

async fn run_steered(
    engine: &mut Engine,
    home: &Path,
    input: &str,
    follow_up: UserInput,
) -> Result<Result<RunOutput, RunError>, Box<dyn Error>> {
    let gate = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    fs::write(home.join("gate"), gate.local_addr()?.port().to_string())?;
    let (sender, mut steering) = tokio::sync::mpsc::channel(1);
    let steer = async {
        let (mut release, _) = timeout(Duration::from_secs(10), gate.accept()).await??;
        sender.try_send(follow_up)?;
        release.write_all(b"ready\n").await?;
        Ok::<_, Box<dyn Error>>(())
    };
    let (output, steered) = tokio::join!(
        engine.run_with_steering(
            RunRequest {
                input: input.into()
            },
            CancellationToken::new(),
            &mut steering
        ),
        steer
    );
    steered?;
    Ok(output)
}

async fn round_trip(home: &Path, input: &str, follow_up: UserInput) -> Result<(), Box<dyn Error>> {
    let Fixture {
        mut engine,
        environment,
        store,
    } = fixture(home, runtime::limits()).await?;
    let output = run_steered(&mut engine, home, input, follow_up).await?;
    let shutdown = engine.shutdown().await;
    let close = environment.close().await;
    let output = output?;
    assert_eq!(output.answer, ANSWER);
    assert_eq!(output.accounting.requests_started, 2);
    assert_eq!(output.accounting.requests_with_final_usage, 2);
    let usage = output.usage.ok_or("missing aggregate usage")?;
    assert_eq!(usage.input_tokens, 65);
    assert_eq!(usage.output_tokens, 39);
    let cache = usage.input_cache.ok_or("missing cache counters")?;
    assert_eq!(cache.read_tokens, Some(10));
    assert_eq!(cache.write_tokens, Some(6));
    shutdown?;
    close?;
    assert!(
        !home.join("instructions-in-argv").exists(),
        "system instructions appeared in the process list"
    );
    assert_eq!(fs::read(home.join("project/effects"))?, b"xx");
    let snapshot = store.load().await?;
    let journal = serde_json::to_string(&snapshot.records)?;
    for private in ["fixture-thinking", "fixture-signature", "fixture-redacted"] {
        assert!(!journal.contains(private));
    }
    let decisions: Vec<_> = snapshot
        .records
        .iter()
        .filter_map(|stored| match &stored.record.kind {
            RecordKind::ModelCompleted { response, .. } => Some((stored.id, &response.action)),
            _ => None,
        })
        .collect();
    assert_eq!(decisions.len(), 2);
    assert!(
        matches!(decisions[0].1, ModelAction::Execute{cells} if cells.len()==2 && cells.iter().all(|cell|cell.code==CELL))
    );
    assert!(matches!(decisions[1].1, ModelAction::Final{answer} if answer==ANSWER));
    let mut completed = 0;
    for stored in &snapshot.records {
        if let RecordKind::CellCompleted {
            model,
            cell,
            outcome,
            ..
        } = &stored.record.kind
        {
            assert_eq!(*model, decisions[0].0);
            assert_eq!(*cell, completed);
            completed += 1;
            assert_eq!(
                *outcome,
                CellResponse::Completed {
                    printed: vec![json!(completed)]
                }
            );
        }
    }
    assert_eq!(completed, 2);
    Ok(())
}

fn assert_batch_instructions(system: &str) {
    assert!(system.contains("mcp__cocoa__propose({cells"));
    assert!(!system.contains("exec({code})"));
    assert!(!system.contains("inside exec"));
    assert!(system.contains("cocoa.load_skill({id}) inside a JavaScript cell"));
}

fn assert_feedback(content: &Value) -> Result<(), Box<dyn Error>> {
    let blocks = content.as_array().ok_or("missing blocks")?;
    // Claude Code can append a text annotation with its local image path.
    assert!(blocks.len() >= 3);
    assert!(blocks[3..].iter().all(|block| {
        block["type"] == "text"
            && block["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("[Image: source: "))
    }));
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "toolu_batch");
    assert_eq!(blocks[0]["is_error"], false);
    let feedback = blocks[0]["content"].as_str().ok_or("missing feedback")?;
    let first = feedback
        .find("\"printed\":[1]")
        .ok_or("missing first print")?;
    let second = feedback
        .find("\"printed\":[2]")
        .ok_or("missing second print")?;
    assert!(first < second);
    assert_eq!(feedback.matches("\"printed\"").count(), 2);
    assert_eq!(blocks[1]["type"], "text");
    assert_eq!(blocks[1]["text"], STEERING);
    assert_eq!(blocks[2]["type"], "image");
    assert_eq!(blocks[2]["source"]["media_type"], "image/png");
    assert_eq!(blocks[2]["source"]["data"], PNG);
    Ok(())
}

fn launcher(home: &Path, script: &str) -> std::io::Result<()> {
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cocoa"), home.join("cocoa"))?;
    let helper = r#"if [[ $1 == claude-mcp ]]; then
    tee -a "$HOME/mcp.log" | "$HOME/cocoa" "$@"
else
    exec "$HOME/cocoa" "$@"
fi"#;
    let cli = format!(
        r#"if [[ $* == *'mcp__cocoa__propose({{cells'* ]]; then touch instructions-in-argv; fi
if [[ -f gate ]]; then
    port=$(<gate)
    rm gate
    read -r -t 10 < "/dev/tcp/127.0.0.1/$port"
fi
{script}"#
    );
    for (name, source) in [("helper", helper), ("claude", cli.as_str())] {
        let path = home.join(name);
        fs::write(&path, format!("#!/bin/bash\nset -euo pipefail\n{source}\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn scripted(home: &Path, replies: &[Option<Value>]) -> std::io::Result<()> {
    for (index, proposal) in replies.iter().enumerate() {
        let session = scripted_session(index);
        if let Some(Some(previous)) = index
            .checked_sub(1)
            .and_then(|previous| replies.get(previous))
        {
            let receipt = json!({"type":"result","session_id":session,"subtype":"success","is_error":false,"stop_reason":"tool_deferred","deferred_tool_use":previous,"usage":{"input_tokens":999,"output_tokens":888}});
            fs::write(
                home.join(format!("receipt-{index}")),
                format!("{receipt}\n"),
            )?;
        }
        let mut frames = vec![
            json!({"type":"system","subtype":"init","session_id":session,"model":MODEL,"tools":[TOOL]}),
        ];
        for event in events(index, proposal.as_ref()) {
            frames.push(json!({"type":"stream_event","event":event,"session_id":session,"parent_tool_use_id":null}));
        }
        let mut result = json!({"type":"result","subtype":"success","is_error":false,"session_id":session,"user_message_uuids":["INPUT_UUID"],"stop_reason":"end_turn","result":ANSWER});
        if proposal.is_some() || index > 0 {
            result["usage"] = json!({"input_tokens":24 + index,"output_tokens":19 + index,"cache_read_input_tokens":5,"cache_creation_input_tokens":3});
        }
        if let Some(proposal) = proposal {
            result["stop_reason"] = json!("tool_deferred");
            result["deferred_tool_use"] = proposal.clone();
            result["result"] = json!("");
        } else if index > 0 {
            result["result"] = json!("one.");
        }
        frames.push(result);
        fs::write(
            home.join(format!("reply-{index}")),
            frames
                .iter()
                .map(|frame| format!("{frame}\n"))
                .collect::<String>(),
        )?;
    }
    fs::write(home.join("frames"), "")?;
    launcher(
        home,
        r#"index=$(wc -l < frames)
if (( index > 0 )); then
    parent=$(printf 'ff3170ea-e396-4299-9d58-%012d' "$((index-1))")
    [[ " $* " == *" --resume $parent --fork-session "* ]]
fi
while (( $# )); do
    if [[ $1 == --system-prompt-file ]]; then cp "$2" "prompt-$index"; break; fi
    shift
done
if [[ -f receipt-$index ]]; then
    IFS= read -r init
    [[ $init == *'"subtype":"initialize"'* ]]
    if [[ -f monitor ]]; then
        # Drain stdin through EOF even if the provider kills the launcher on rejection.
        port=$(<monitor)
        exec 3>"/dev/tcp/127.0.0.1/$port"
        { cat "receipt-$index"; cat >&3; printf EOF >&3; } | cat
        exit 0
    fi
    cat "receipt-$index"
fi
IFS= read -r frame
printf '%s\n' "$frame" >> frames
uuid=$(printf '%s\n' "$frame" | sed -n 's/.*"uuid":"\([a-f0-9-]*\)".*/\1/p')
[[ ${#uuid} == 36 ]]
if [[ -f stream ]]; then
    port=$(<stream)
    while IFS= read -r -N 1 -t 5 byte; do printf '%s' "$byte"; done < "/dev/tcp/127.0.0.1/$port"
fi
sed "s/INPUT_UUID/$uuid/g" "reply-$index""#,
    )
}

fn scripted_session(index: usize) -> String {
    format!("ff3170ea-e396-4299-9d58-{index:012}")
}

fn call() -> Value {
    json!({"id":"toolu_batch","name":TOOL,"input":{"cells":[CELL,CELL]}})
}

fn events(index: usize, proposal: Option<&Value>) -> Vec<Value> {
    let id = format!("msg_{index}");
    let (block, delta, reason) = if let Some(call) = proposal {
        (
            json!({"type":"tool_use","id":call["id"],"name":TOOL,"input":{}}),
            json!({"type":"input_json_delta","partial_json":call["input"].to_string()}),
            "tool_use",
        )
    } else {
        (
            json!({"type":"text","text":""}),
            json!({"type":"text_delta","text":if index == 0 { ANSWER } else { "The difference is " }}),
            "end_turn",
        )
    };
    let mut events = vec![
        json!({"type":"message_start","message":{"type":"message","id":id,"role":"assistant","model":MODEL,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":24 + index,"output_tokens":1,"cache_read_input_tokens":5,"cache_creation_input_tokens":3}}}),
    ];
    if proposal.is_some() {
        events.extend([
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"fixture-thinking"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"fixture-signature"}}),
            json!({"type":"content_block_stop","index":0}),
        ]);
    }
    let redacted = usize::from(proposal.is_some());
    let decision = redacted + 1;
    events.extend([
        json!({"type":"content_block_start","index":redacted,"content_block":{"type":"redacted_thinking","data":"fixture-redacted"}}),
        json!({"type":"content_block_stop","index":redacted}),
        json!({"type":"content_block_start","index":decision,"content_block":block}),
        json!({"type":"content_block_delta","index":decision,"delta":delta}),
        json!({"type":"content_block_stop","index":decision}),
    ]);
    if proposal.is_none() && index > 0 {
        events.extend([
            json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"o"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"ne."}}),
            json!({"type":"content_block_stop","index":2}),
        ]);
    }
    events.extend([
        json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"output_tokens":19 + index}}),
        json!({"type":"message_stop"}),
    ]);
    events
}
