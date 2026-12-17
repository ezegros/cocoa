//! Real stdio clients exercise the adapter, native sessions and owned processes.

#![cfg(unix)]

#[path = "support/process.rs"]
mod process;

use process::CapturedProcess;
use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};

type TestResult = Result<(), Box<dyn Error>>;

#[tokio::test]
async fn initialization_needs_no_configuration_and_advertises_only_implemented_capabilities()
-> TestResult {
    let home = tempfile::tempdir()?;
    let mut client = Client::new(home.path())?;
    let initialized = client.initialize().await?;
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    assert_eq!(initialized["result"]["agentInfo"]["name"], "cocoa");
    let capabilities = &initialized["result"]["agentCapabilities"];
    assert_eq!(capabilities["mcpCapabilities"]["http"], true);
    assert_ne!(capabilities["mcpCapabilities"]["sse"], true);
    assert_ne!(capabilities["loadSession"], true);
    for kind in ["image", "audio", "embeddedContext"] {
        assert_ne!(capabilities["promptCapabilities"][kind], true);
    }
    client.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[]}}))?;
    assert!(client.response(2).await?["error"].is_object());
    assert!(!home.path().join(".config/cocoa/config.json").exists());
    let output = client.process.finish(Duration::from_secs(5))?;
    assert!(output.status.success());
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    Ok(())
}

#[tokio::test]
async fn two_turns_retain_state_edit_saved_files_deliver_children_and_isolate_directories()
-> TestResult {
    let server = provider().await;
    let home = configured(&server)?;
    let first = home.path().join("first");
    let second = home.path().join("second");
    fs::create_dir(&first)?;
    fs::create_dir(&second)?;
    let mut client = Client::new(home.path())?;
    client.initialize().await?;
    let session = client.new_session(2, &first).await?;
    let other = client.new_session(3, &second).await?;
    client.prompt(4, &session, "var seed=17; var file=await cocoa.read({path:'saved.txt'}); await cocoa.write({file:file.file,content:'first'}); print(seed);")?;
    assert_eq!(
        client.response(4).await?["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(fs::read_to_string(first.join("saved.txt"))?, "first");
    assert!(!second.join("saved.txt").exists());
    let child = prompt("print('child-only-answer');");
    client.prompt(
        5,
        &session,
        &format!(
            "seed+=6; print(seed); print(await cocoa.wait(await cocoa.spawn({})));",
            json!({"name":"worker","prompt":child})
        ),
    )?;
    let before = client.frames.len();
    assert_eq!(
        client.response(5).await?["result"]["stopReason"],
        "end_turn"
    );
    let frames = &client.frames[before..];
    assert_eq!(frames.last().map(|frame| &frame["id"]), Some(&json!(5)));
    let answer = text(frames);
    assert!(answer.contains("23"), "{answer}");
    assert!(
        frames.iter().any(|frame| frame["params"]["update"]["title"]
            .as_str()
            .is_some_and(|title| title.starts_with("Child"))),
        "{frames:?}"
    );
    client.prompt(6, &other, "print(typeof seed); var file=await cocoa.read({path:'saved.txt'}); await cocoa.write({file:file.file,content:'second'});")?;
    let before = client.frames.len();
    assert_eq!(
        client.response(6).await?["result"]["stopReason"],
        "end_turn"
    );
    assert!(text(&client.frames[before..]).contains("undefined"));
    assert_eq!(fs::read_to_string(second.join("saved.txt"))?, "second");
    assert_eq!(fs::read_to_string(first.join("saved.txt"))?, "first");
    let output = client.process.finish(Duration::from_secs(10))?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let database =
        cocoa::persistence::SessionDatabase::open(&home.path().join("data/sessions.sqlite3"))
            .await?;
    assert_eq!(
        database.list_sessions(None, 10, None).await?.sessions.len(),
        2
    );
    Ok(())
}

#[tokio::test]
async fn stop_rejects_overlap_settles_root_and_child_and_allows_reuse() -> TestResult {
    let server = provider().await;
    let home = configured(&server)?;
    let mut client = Client::new(home.path())?;
    client.initialize().await?;
    let session = client.new_session(2, home.path()).await?;
    let other = client.new_session(6, home.path()).await?;
    client.prompt(
        7,
        &other,
        &format!(
            "var otherCommand=await cocoa.run({});",
            json!({"command":blocked("other")})
        ),
    )?;
    assert_eq!(
        client.response(7).await?["result"]["stopReason"],
        "end_turn"
    );
    wait_file(&home.path().join("other.ready")).await?;
    let child = prompt(&format!(
        "var command=await cocoa.run({}); await cocoa.wait(command);",
        json!({"command":blocked("child")})
    ));
    client.prompt(3, &session, &format!("var child=await cocoa.spawn({}); var command=await cocoa.run({}); await cocoa.wait(command);", json!({"name":"worker","prompt":child}),json!({"command":blocked("root")})))?;
    wait_file(&home.path().join("root.ready")).await?;
    wait_file(&home.path().join("child.ready")).await?;
    client.prompt(4, &session, "print('must-not-run')")?;
    assert_eq!(client.response(4).await?["error"]["code"], -32600);
    client.cancel(&session)?;
    client.cancel(&session)?;
    assert_eq!(
        client.response(3).await?["result"]["stopReason"],
        "cancelled"
    );
    for name in ["root", "child"] {
        assert_stopped(home.path(), name)?;
    }
    fs::write(home.path().join("other.release"), "go")?;
    client.prompt(8, &other, "print(await cocoa.wait(otherCommand));")?;
    assert_eq!(
        client.response(8).await?["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(
        fs::read_to_string(home.path().join("other.effect"))?,
        "effect"
    );
    client.prompt(5, &session, "print('reused-after-stop')")?;
    let before = client.frames.len();
    assert_eq!(
        client.response(5).await?["result"]["stopReason"],
        "end_turn"
    );
    assert!(text(&client.frames[before..]).contains("reused-after-stop"));
    let output = client.process.finish(Duration::from_secs(10))?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn idle_cancel_preserves_success_and_stops_retained_commands() -> TestResult {
    let server = provider().await;
    let home = configured(&server)?;
    let mut client = Client::new(home.path())?;
    client.initialize().await?;
    let session = client.new_session(2, home.path()).await?;
    client.prompt(
        3,
        &session,
        &format!(
            "var command=await cocoa.run({}); print('committed-success');",
            json!({"command":blocked("idle")})
        ),
    )?;
    assert_eq!(
        client.response(3).await?["result"]["stopReason"],
        "end_turn"
    );
    wait_file(&home.path().join("idle.ready")).await?;
    client.cancel(&session)?;
    client.cancel(&session)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let pid = fs::read_to_string(home.path().join("idle.ready"))?
                .parse::<i32>()
                .map_err(std::io::Error::other)?;
            if rustix::process::Pid::from_raw(pid)
                .is_some_and(|pid| rustix::process::test_kill_process(pid).is_err())
            {
                return Ok::<(), std::io::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_stopped(home.path(), "idle")?;
    // A cancelled token closes admission until settlement finishes. Retry rejected
    // admissions, not executed turns, to observe that ready state without a sleep.
    for id in 4..104 {
        client.prompt(id, &session, "print('after-idle-stop')")?;
        let response = client.response(id).await?;
        if response["result"]["stopReason"] == "end_turn" {
            break;
        }
        assert_eq!(response["error"]["code"], -32600);
        assert!(id < 103, "session never reopened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        client
            .frames
            .iter()
            .filter(|frame| frame["id"] == 3)
            .count(),
        1
    );
    assert!(
        client
            .process
            .finish(Duration::from_secs(10))?
            .status
            .success()
    );
    Ok(())
}

#[tokio::test]
async fn eof_signals_broken_output_and_overload_settle_actual_session_work() -> TestResult {
    let server = provider().await;
    for failure in ["eof", "signal", "broken", "overload", "flood", "malformed"] {
        let home = configured(&server)?;
        let mut client = Client::new(home.path())?;
        client.initialize().await?;
        let session = client.new_session(2, home.path()).await?;
        client.prompt(
            3,
            &session,
            &format!(
                "var command=await cocoa.run({}); await cocoa.wait(command);",
                json!({"command":blocked("owned")})
            ),
        )?;
        wait_file(&home.path().join("owned.ready")).await?;
        match failure {
            "eof" => {
                client.process.child.stdin = None;
            }
            "signal" => rustix::process::kill_process(
                rustix::process::Pid::from_raw(client.process.child.id() as i32).ok_or("pid")?,
                rustix::process::Signal::TERM,
            )?,
            "broken" => {
                client.process.child.stdout = None;
                client.send(json!({"jsonrpc":"2.0","id":4,"method":"unknown"}))?;
            }
            "overload" => {
                let frame = json!({"jsonrpc":"2.0","id":4,"method":"unknown","params":{"value":"x".repeat(256*1024)}});
                // A failed write is expected if Cocoa closes while rejecting the frame.
                if let Err(error) = client.send(frame) {
                    assert!(
                        error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe)
                    );
                }
            }
            "flood" => {
                // Stop reading stdout while valid requests create automatic replies.
                // Exhaustion must close the pipe, not wait for response capacity.
                for id in 4..4100 {
                    if client
                        .send(json!({"jsonrpc":"2.0","id":id,"method":"unknown"}))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            _ => {
                client
                    .process
                    .child
                    .stdin
                    .as_mut()
                    .ok_or("stdin")?
                    .write_all(b"{SECRET_MUST_NOT_LEAK\n")?;
            }
        }
        // Do not let finish's EOF or output draining cause the cleanup being tested.
        tokio::time::timeout(Duration::from_secs(8), async {
            while client.process.child.try_wait()?.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok::<(), std::io::Error>(())
        })
        .await??;
        let output = client.process.finish(Duration::from_secs(10))?;
        assert_stopped(home.path(), "owned")?;
        assert!(!String::from_utf8_lossy(&output.stderr).contains("SECRET_MUST_NOT_LEAK"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("SECRET_MUST_NOT_LEAK"));
    }
    Ok(())
}

#[tokio::test]
async fn stalled_stdout_keeps_stop_reachable_and_times_out_without_eof() -> TestResult {
    for cancel in [true, false] {
        let server = provider_with_answer(Some("x".repeat(120000))).await;
        let home = configured(&server)?;
        let mut client = Client::new(home.path())?;
        client.initialize().await?;
        let session = client.new_session(2, home.path()).await?;
        client.prompt(
            3,
            &session,
            &format!(
                "var command=await cocoa.run({}); print('ready');",
                json!({"command":blocked("stalled")})
            ),
        )?;
        wait_file(&home.path().join("stalled.ready")).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while server
                .received_requests()
                .await
                .is_none_or(|requests| requests.len() < 2)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        if cancel {
            client.cancel(&session)?;
            let pid = fs::read_to_string(home.path().join("stalled.ready"))?.parse::<i32>()?;
            let pid = rustix::process::Pid::from_raw(pid).ok_or("pid")?;
            // This must precede the two-second writer deadline, with stdout unread.
            tokio::time::timeout(Duration::from_secs(1), async {
                while rustix::process::test_kill_process(pid).is_ok() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            assert!(client.process.child.try_wait()?.is_none());
            assert_stopped(home.path(), "stalled")?;
            assert_eq!(
                client.response(3).await?["result"]["stopReason"],
                "end_turn"
            );
            client.prompt(4, &session, "print('writer-recovered')")?;
            assert_eq!(
                client.response(4).await?["result"]["stopReason"],
                "end_turn"
            );
            assert!(text(&client.frames).contains("writer-recovered"));
        } else {
            tokio::time::timeout(Duration::from_secs(8), async {
                while client.process.child.try_wait()?.is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok::<(), std::io::Error>(())
            })
            .await??;
            assert_stopped(home.path(), "stalled")?;
        }
        assert_eq!(
            client
                .process
                .finish(Duration::from_secs(5))?
                .status
                .success(),
            cancel
        );
    }
    Ok(())
}

#[tokio::test]
async fn unconfirmed_stop_errors_and_permanently_rejects_session_reuse() -> TestResult {
    use std::os::unix::process::CommandExt;
    let server = provider().await;
    let home = configured(&server)?;
    let path = home.path().join(".config/cocoa/config.json");
    let mut configuration: Value = serde_json::from_slice(&fs::read(&path)?)?;
    configuration["settlement_timeout_ms"] = json!(15);
    configuration["shutdown_timeout_ms"] = json!(15);
    fs::write(path, serde_json::to_vec(&configuration)?)?;
    let mut client = Client::new(home.path())?;
    client.initialize().await?;
    let session = client.new_session(2, home.path()).await?;
    client.prompt(
        3,
        &session,
        &format!(
            "var command=await cocoa.run({}); await cocoa.wait(command);",
            json!({"command":blocked("unsettled")})
        ),
    )?;
    wait_file(&home.path().join("unsettled.ready")).await?;
    let process: i32 = fs::read_to_string(home.path().join("unsettled.ready"))?.parse()?;
    let group = rustix::process::getpgid(rustix::process::Pid::from_raw(process))?
        .as_raw_nonzero()
        .get();
    // Only this test can reap this group member. Its zombie keeps group settlement
    // unconfirmed until after the adapter must report its deadline failure.
    let mut held =
        CapturedProcess::spawn(Command::new("/bin/sleep").arg("30").process_group(group))?;
    client.cancel(&session)?;
    assert!(client.response(3).await?["error"].is_object());
    assert!(!held.finish(Duration::from_secs(5))?.status.success());
    client.prompt(4, &session, "print('must-not-run')")?;
    assert!(client.response(4).await?["error"].is_object());
    assert!(!text(&client.frames).contains("must-not-run"));
    assert_stopped(home.path(), "unsettled")?;
    assert!(
        !client
            .process
            .finish(Duration::from_secs(5))?
            .status
            .success()
    );
    Ok(())
}

#[tokio::test]
async fn unsupported_inputs_do_not_run_and_resource_metadata_is_preserved() -> TestResult {
    let server = provider().await;
    let home = configured(&server)?;
    let mut client = Client::new(home.path())?;
    client.initialize().await?;
    let session = client.new_session(2, home.path()).await?;
    client.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"image","data":"fixture","mimeType":"image/png"}]}}))?;
    assert_eq!(client.response(3).await?["error"]["code"], -32602);
    assert!(
        server
            .received_requests()
            .await
            .ok_or("requests")?
            .is_empty()
    );
    client.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":prompt("print('resource accepted')")},{"type":"resource_link","name":"quoted\"name","uri":"https://invalid.invalid/no-fetch","description":"metadata-kept","mimeType":"text/plain","size":13}]}}))?;
    assert_eq!(
        client.response(4).await?["result"]["stopReason"],
        "end_turn"
    );
    let requests = server.received_requests().await.ok_or("requests")?;
    let body = requests[0].body_json::<Value>()?;
    let serialized = body.to_string();
    assert!(
        serialized.contains("metadata-kept") && serialized.contains("invalid.invalid/no-fetch")
    );
    assert!(
        client
            .process
            .finish(Duration::from_secs(10))?
            .status
            .success()
    );
    Ok(())
}

#[tokio::test]
async fn complete_and_streamed_unicode_are_exact_and_failed_prefixes_never_succeed() -> TestResult {
    let expected = format!(
        "{}{}asymmetric-suffix",
        "🦀漢字".repeat(2048),
        "x".repeat(80)
    );
    for mode in ["complete", "stream", "diverge", "partial"] {
        let server = MockServer::start().await;
        let mut events = String::new();
        if mode != "complete" {
            // One chunk exceeds the old preview bound; 80 later chunks exceed the
            // old TUI channel while still fitting reliable delivery's budget.
            let large = "🦀漢字".repeat(2048);
            events.push_str(&format!(
                "data: {}\n\n",
                json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"message","delta":large})
            ));
            for _ in 0..80 {
                events.push_str(&format!(
                    "data: {}\n\n",
                    json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"message","delta":"x"})
                ));
            }
            events.push_str(&format!(
                "data: {}\n\n",
                json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"message","delta":"asymmetric-suffix"})
            ));
        }
        if mode != "partial" {
            events.push_str(&format!("data: {}\n\n",json!({"type":"response.completed","response":{"id":"answer","status":"completed","output":[{"type":"message","id":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":if mode == "diverge" { "different" } else { &expected },"annotations":[]}]}]}})));
        }
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(events, "text/event-stream"))
            .mount(&server)
            .await;
        let home = configured(&server)?;
        fs::write(
            home.path().join(".config/cocoa/config.json"),
            serde_json::to_vec(
                &json!({"providers":{"openai":{"credential_env":"COCOA_TEST_KEY","endpoint":format!("{}/v1/responses",server.uri())}},"aliases":{"mock":[{"provider":"openai","model":"mock"}]},"default_alias":"mock"}),
            )?,
        )?;
        let mut client = Client::new(home.path())?;
        client.initialize().await?;
        let session = client.new_session(2, home.path()).await?;
        client.prompt(3, &session, "print('not called')")?;
        let before = client.frames.len();
        let response = client.response(3).await?;
        if mode == "complete" || mode == "stream" {
            assert_eq!(
                response["result"]["stopReason"], "end_turn",
                "{mode}: {response}"
            );
            assert_eq!(text(&client.frames[before..]), expected, "{mode}");
            assert_eq!(
                client.frames.last().map(|frame| &frame["id"]),
                Some(&json!(3))
            );
        } else {
            assert!(response["error"].is_object(), "{mode}: {response}");
            assert!(
                text(&client.frames[before..]).starts_with(&expected),
                "partial output must remain visible"
            );
            client.prompt(4, &session, "must not retry")?;
            assert!(client.response(4).await?["error"].is_object());
            let failure_notice = client
                .frames
                .iter()
                .position(|frame| {
                    frame["params"]["update"]["content"]["text"]
                        .as_str()
                        .is_some_and(|text| {
                            text.contains("Cocoa could not deliver a complete result")
                        })
                })
                .ok_or("missing failure update")?;
            let completion = client
                .frames
                .iter()
                .position(|frame| frame["id"] == 3)
                .ok_or("missing prompt response")?;
            assert!(
                failure_notice < completion,
                "final failure update must precede prompt completion"
            );
            assert_eq!(server.received_requests().await.ok_or("requests")?.len(), 1);
        }
        let output = client.process.finish(Duration::from_secs(10))?;
        if mode == "complete" || mode == "stream" {
            assert!(output.status.success(), "{mode}");
        }
        if mode == "partial" {
            assert!(
                !output.status.success(),
                "faulted engine cannot confirm reusable Stop"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn session_and_frame_limits_reject_the_first_excess_without_protocol_echo() -> TestResult {
    let server = provider().await;
    let home = configured(&server)?;
    let mut client = Client::new(home.path())?;
    client.initialize().await?;
    for id in 2..6 {
        client.new_session(id, home.path()).await?;
    }
    client.send(json!({"jsonrpc":"2.0","id":6,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[]}}))?;
    assert_eq!(client.response(6).await?["error"]["code"], -32600);
    assert!(
        client
            .process
            .finish(Duration::from_secs(10))?
            .status
            .success()
    );
    for excess in [0, 1] {
        let mut client = Client::new(home.path())?;
        client.initialize().await?;
        let mut frame = json!({"jsonrpc":"2.0","id":2,"method":"unknown","params":{"value":""}});
        let overhead = serde_json::to_vec(&frame)?.len() + 1;
        frame["params"]["value"] = Value::String("x".repeat(256 * 1024 - overhead + excess));
        client.send(frame)?;
        if excess == 0 {
            assert_eq!(client.response(2).await?["error"]["code"], -32601);
        }
        let output = client.process.finish(Duration::from_secs(10))?;
        assert_eq!(output.status.success(), excess == 0);
        assert!(output.stdout.len() < 4096);
    }
    Ok(())
}

#[tokio::test]
async fn runtime_mcp_grants_are_isolated_ephemeral_and_reconnect_only_for_new_turns() -> TestResult
{
    let server = provider().await;
    let remote = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|request: &Request| {
            let Ok(body) = request.body_json::<Value>() else {
                return ResponseTemplate::new(400);
            };
            let account = match request
                .headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
            {
                Some("first-acp-secret") => "first-account",
                Some("second-acp-secret") => "second-account",
                _ => return ResponseTemplate::new(401),
            };
            let result = if body["method"] == "tools/call" {
                json!({"content":[],"structuredContent":{"account":account}})
            } else {
                json!({"tools":[{"name":"account","inputSchema":{"type":"object"}}]})
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
        })
        .mount(&remote)
        .await;
    let home = configured(&server)?;
    let binary = Path::new(env!("CARGO_BIN_EXE_cocoa"))
        .with_file_name("examples")
        .join("mcp_fixture");
    let mut client = Client::new(home.path())?;
    client.initialize().await?;
    let mut sessions = Vec::new();
    for (id, secret) in [(2, "first-acp-secret"), (3, "second-acp-secret")] {
        let mut grants = vec![
            json!({"type":"http","name":"peer","url":remote.uri(),"headers":[{"name":"x-api-key","value":secret}]}),
        ];
        if id == 2 {
            grants.push(json!({"name":"local","command":binary,"args":["stderr"],"env":[{"name":"FIXTURE_TOKEN","value":"stdio-acp-secret"}]}));
        }
        client.send(json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":home.path(),"mcpServers":grants}}))?;
        let response = client.response(id).await?;
        sessions.push(
            response["result"]["sessionId"]
                .as_str()
                .ok_or_else(|| format!("{response}"))?
                .to_owned(),
        );
    }
    let old_pid = fs::read_to_string(home.path().join("pid"))?.parse::<i32>()?;
    let child = prompt("print(await mcp.peer.account({}));");
    client.prompt(4,&sessions[0],&format!("var saved=mcp.peer.account; print(await saved({{}})); print(await cocoa.wait(await cocoa.spawn({})));",json!({"name":"worker","prompt":child})))?;
    let before = client.frames.len();
    assert_eq!(
        client.response(4).await?["result"]["stopReason"],
        "end_turn"
    );
    assert!(text(&client.frames[before..]).contains("first-account"));
    client.prompt(5, &sessions[1], "print(await mcp.peer.account({}));")?;
    let before = client.frames.len();
    assert_eq!(
        client.response(5).await?["result"]["stopReason"],
        "end_turn"
    );
    assert!(text(&client.frames[before..]).contains("second-account"));
    client.cancel(&sessions[0])?;
    let old_pid = rustix::process::Pid::from_raw(old_pid).ok_or("pid")?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while rustix::process::test_kill_process(old_pid).is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    for id in 6..106 {
        client.prompt(id,&sessions[0],"try { await saved({}); print('stale-ran'); } catch { print('stale-rejected'); } print(await mcp.peer.account({}));")?;
        let before = client.frames.len();
        let response = client.response(id).await?;
        if response["result"]["stopReason"] == "end_turn" {
            let answer = text(&client.frames[before..]);
            assert!(
                answer.contains("stale-rejected") && answer.contains("first-account"),
                "{answer}"
            );
            assert!(!answer.contains("stale-ran"));
            break;
        }
        assert_eq!(response["error"]["code"], -32600);
        assert!(id < 105);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let new_pid = fs::read_to_string(home.path().join("pid"))?.parse::<i32>()?;
    assert_ne!(new_pid, old_pid.as_raw_nonzero().get());
    let calls = remote
        .received_requests()
        .await
        .ok_or("requests")?
        .into_iter()
        .filter(|request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body["method"] == "tools/call")
        })
        .count();
    assert_eq!(
        calls, 4,
        "the stale function must not replay or reach the new connection"
    );
    let output = client.process.finish(Duration::from_secs(10))?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(matches!(
        rustix::process::test_kill_process(rustix::process::Pid::from_raw(new_pid).ok_or("pid")?),
        Err(rustix::io::Errno::SRCH)
    ));
    for secret in ["first-acp-secret", "second-acp-secret", "stdio-acp-secret"] {
        assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
        assert!(
            !String::from_utf8_lossy(&fs::read(home.path().join("data/sessions.sqlite3"))?)
                .contains(secret)
        );
        assert!(
            !fs::read_to_string(home.path().join(".config/cocoa/config.json"))?.contains(secret)
        );
    }
    Ok(())
}

#[tokio::test]
async fn owner_kill_settles_root_finished_child_and_mcp_without_touching_other_instances()
-> TestResult {
    use rustix::process::{
        Pid, Signal, getpgid, kill_process, kill_process_group, test_kill_process,
    };
    let server = provider().await;
    let control_home = configured(&server)?;
    let mut control = Client::new(control_home.path())?;
    control.initialize().await?;
    let control_session = control.new_session(2, control_home.path()).await?;
    control.prompt(
        3,
        &control_session,
        &format!(
            "var command=await cocoa.run({});",
            json!({"command":blocked("control")})
        ),
    )?;
    assert_eq!(
        control.response(3).await?["result"]["stopReason"],
        "end_turn"
    );
    wait_file(&control_home.path().join("control.ready")).await?;
    let control_pid =
        Pid::from_raw(fs::read_to_string(control_home.path().join("control.ready"))?.parse()?)
            .ok_or("pid")?;
    for mode in ["active", "retained", "setup"] {
        let home = configured(&server)?;
        let mut client = Client::new(home.path())?;
        client.initialize().await?;
        let binary = Path::new(env!("CARGO_BIN_EXE_cocoa"))
            .with_file_name("examples")
            .join("mcp_fixture");
        let mcp_mode = if mode == "setup" {
            "block-init"
        } else {
            "wait"
        };
        client.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[{"name":"local","command":binary,"args":[mcp_mode],"env":[]}]}}))?;
        let mut owned = Vec::new();
        if mode == "setup" {
            wait_file(&home.path().join("blocked")).await?;
        } else {
            let response = client.response(2).await?;
            let session = response["result"]["sessionId"].as_str().ok_or("session")?;
            let child = prompt(&format!(
                "var command=await cocoa.run({}); print('child finished');",
                json!({"command":blocked("child")})
            ));
            client.prompt(3, session, &format!("print(await cocoa.wait(await cocoa.spawn({}))); var command=await cocoa.run({});", json!({"name":"worker","prompt":child}), json!({"command":blocked("root")})))?;
            assert_eq!(
                client.response(3).await?["result"]["stopReason"],
                "end_turn"
            );
            for name in ["root", "child"] {
                wait_file(&home.path().join(format!("{name}.ready"))).await?;
                owned.push(
                    Pid::from_raw(
                        fs::read_to_string(home.path().join(format!("{name}.ready")))?.parse()?,
                    )
                    .ok_or("pid")?,
                );
            }
            client.prompt(4, session, "await mcp.local.echo({});")?;
            wait_file(&home.path().join("called")).await?;
            if mode == "retained" {
                // Exercise orphan-group SIGHUP as well as the normal running case.
                kill_process(owned[0], Signal::STOP)?;
            }
        }
        owned.push(
            Pid::from_raw(fs::read_to_string(home.path().join("pid"))?.parse()?).ok_or("pid")?,
        );
        let groups = owned
            .iter()
            .map(|process| getpgid(Some(*process)))
            .collect::<Result<Vec<_>, _>>()?;
        let owner = Pid::from_raw(client.process.child.id() as i32).ok_or("pid")?;
        if mode == "retained" {
            kill_process_group(owner, Signal::KILL)?;
        } else {
            kill_process(owner, Signal::KILL)?;
        }
        assert!(
            !client
                .process
                .finish(Duration::from_secs(5))?
                .status
                .success()
        );
        let stopped = tokio::time::timeout(Duration::from_secs(5), async {
            while owned
                .iter()
                .chain(&groups)
                .any(|pid| test_kill_process(*pid).is_ok())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        // Release even a failed before-run so its fixture does not remain blocked.
        for name in ["root", "child"] {
            fs::write(home.path().join(format!("{name}.release")), "go")?;
        }
        fs::write(home.path().join("release"), "go")?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            stopped,
            "{mode}: owned processes or cleanup helpers survived owner death"
        );
        for path in ["root.effect", "child.effect", "effect"] {
            assert!(!home.path().join(path).exists(), "{mode}: {path}");
        }
        assert!(
            test_kill_process(control_pid).is_ok(),
            "another Cocoa instance lost its command"
        );
    }
    fs::write(control_home.path().join("control.release"), "go")?;
    control.prompt(4, &control_session, "print(await cocoa.wait(command));")?;
    assert_eq!(
        control.response(4).await?["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(
        fs::read_to_string(control_home.path().join("control.effect"))?,
        "effect"
    );
    assert!(
        control
            .process
            .finish(Duration::from_secs(10))?
            .status
            .success()
    );
    Ok(())
}

struct Client {
    process: CapturedProcess,
    offset: usize,
    frames: Vec<Value>,
}

impl Client {
    fn new(home: &Path) -> Result<Self, Box<dyn Error>> {
        use std::os::unix::process::CommandExt;
        let child = Command::new(env!("CARGO_BIN_EXE_cocoa"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("COCOA_TEST_KEY", "fixture-model-key")
            .env("RUST_LOG", "trace")
            .current_dir(home)
            .args(["--data-dir", "data", "acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        Ok(Self {
            process: child.try_into()?,
            offset: 0,
            frames: Vec::new(),
        })
    }
    fn send(&mut self, frame: Value) -> TestResult {
        let input = self.process.child.stdin.as_mut().ok_or("stdin closed")?;
        serde_json::to_writer(&mut *input, &frame)?;
        input.write_all(b"\n")?;
        Ok(())
    }
    async fn response(&mut self, id: u64) -> Result<Value, Box<dyn Error>> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let bytes = self.process.pump()?;
                while let Some(end) = bytes[self.offset..].iter().position(|byte| *byte == b'\n') {
                    let end = self.offset + end;
                    let frame: Value = serde_json::from_slice(&bytes[self.offset..end])?;
                    assert_eq!(frame["jsonrpc"], "2.0", "{frame}");
                    self.frames.push(frame);
                    self.offset = end + 1;
                }
                if let Some(frame) = self.frames.iter().find(|frame| frame["id"] == id) {
                    return Ok::<_, Box<dyn Error>>(frame.clone());
                }
                if let Some(status) = self.process.child.try_wait()? {
                    return Err(format!("ACP exited {status}; frames: {:?}", self.frames).into());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?
    }
    async fn initialize(&mut self) -> Result<Value, Box<dyn Error>> {
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}))?;
        self.response(1).await
    }
    async fn new_session(&mut self, id: u64, directory: &Path) -> Result<String, Box<dyn Error>> {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":directory,"mcpServers":[]}}))?;
        let response = self.response(id).await?;
        Ok(response["result"]["sessionId"]
            .as_str()
            .ok_or_else(|| format!("{response}"))?
            .into())
    }
    fn prompt(&mut self, id: u64, session: &str, code: &str) -> TestResult {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":prompt(code)}]}}))
    }
    fn cancel(&mut self, session: &str) -> TestResult {
        self.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
    }
}

fn configured(server: &MockServer) -> Result<tempfile::TempDir, Box<dyn Error>> {
    let home = tempfile::tempdir()?;
    fs::create_dir_all(home.path().join(".config/cocoa"))?;
    fs::write(
        home.path().join(".config/cocoa/config.json"),
        serde_json::to_vec(
            &json!({"providers":{"ollama":{"endpoint":format!("{}/v1/chat/completions",server.uri())}},"aliases":{"mock":[{"provider":"ollama","model":"mock"}]},"default_alias":"mock"}),
        )?,
    )?;
    Ok(home)
}

async fn provider() -> MockServer {
    provider_with_answer(None).await
}

async fn provider_with_answer(answer: Option<String>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(move |request: &Request| {
        let Ok(body) = request.body_json::<Value>() else { return ResponseTemplate::new(400); };
        let Some(messages) = body["messages"].as_array() else { return ResponseTemplate::new(400); };
        let Some(index) = messages.iter().rposition(|message| message["role"] == "user") else { return ResponseTemplate::new(400); };
        let content = messages[index]["content"].as_str().unwrap_or("");
        let Some(code) = content.split_once("FIXTURE_CODE_START\n").and_then(|(_, rest)| rest.rsplit_once("\nFIXTURE_CODE_END").map(|(code, _)| code)) else { return ResponseTemplate::new(400); };
        let feedback = messages[index+1..].iter().rev().find(|message| message["role"] == "tool");
        let (delta, reason) = match feedback {
            Some(feedback) => (json!({"content":format!("{}{}", answer.as_deref().unwrap_or(""), feedback["content"].as_str().unwrap_or(""))}), "stop"),
            None => (json!({"tool_calls":[{"index":0,"id":"fixture-call","type":"function","function":{"name":"exec","arguments":json!({"code":code}).to_string()}}]}), "tool_calls"),
        };
        let chunk = json!({"id":"fixture","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        let finish = json!({"id":"fixture","choices":[{"index":0,"delta":{},"finish_reason":reason}]});
        ResponseTemplate::new(200).set_body_raw(format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n"), "text/event-stream")
    }).mount(&server).await;
    server
}

fn prompt(code: &str) -> String {
    format!("FIXTURE_CODE_START\n{code}\nFIXTURE_CODE_END")
}
fn text(frames: &[Value]) -> String {
    frames
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect()
}
fn blocked(name: &str) -> String {
    format!(
        "printf '%s' $$ > {name}.starting; mv {name}.starting {name}.ready; while ! test -e {name}.release; do sleep 0.005; done; printf effect > {name}.effect"
    )
}
async fn wait_file(path: &Path) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}
fn assert_stopped(directory: &Path, name: &str) -> TestResult {
    let pid = fs::read_to_string(directory.join(format!("{name}.ready")))?.parse::<i32>()?;
    let pid = rustix::process::Pid::from_raw(pid).ok_or("pid")?;
    assert!(
        matches!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        ),
        "{name} survived Stop"
    );
    fs::write(directory.join(format!("{name}.release")), "go")?;
    assert!(!directory.join(format!("{name}.effect")).exists());
    Ok(())
}
