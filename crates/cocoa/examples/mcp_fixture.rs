//! Real stdio MCP peer for integration tests. All state stays in its supplied cwd.

use std::{
    error::Error,
    fs::{self, OpenOptions},
    io::{self, BufRead, Read, Write},
    path::Path,
    time::Duration,
};

use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn Error>> {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(124);
    });
    let mode = std::env::args().nth(1).ok_or("missing mode")?;
    if mode == "descendant" {
        fs::write("descendant-ready", "ready")?;
        block("release-descendant");
        return Ok(());
    }
    fs::write("pid", std::process::id().to_string())?;
    if mode == "stderr" {
        let secret = std::env::var("FIXTURE_TOKEN")?;
        for _ in 0..100_000 {
            writeln!(io::stderr(), "private stderr {secret}")?;
        }
    }
    let mut initialized = false;
    let mut queued = Vec::new();
    let mut input = io::stdin().lock();
    for _ in 0..256 {
        let mut line = String::new();
        if input.by_ref().take(2 * 1024 * 1024).read_line(&mut line)? == 0 {
            break;
        }
        let request: Value = serde_json::from_str(&line)?;
        writeln!(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open("traffic.jsonl")?,
            "{request}"
        )?;
        let id = request["id"].clone();
        let result = match request["method"].as_str() {
            Some("initialize") => {
                assert_eq!(request["params"]["protocolVersion"], "2025-11-25");
                assert_eq!(request["params"]["capabilities"], json!({}));
                match mode.as_str() {
                    "malformed" => {
                        println!("not-json-private-secret");
                        block("release");
                        return Ok(());
                    }
                    "oversized" => {
                        io::stdout().write_all(&vec![b'x'; 1024 * 1024 + 1])?;
                        io::stdout().flush()?;
                        block("release");
                        return Ok(());
                    }
                    "partial" => {
                        print!("{{\"jsonrpc\":");
                        io::stdout().flush()?;
                        return Ok(());
                    }
                    "wrong-id" => {
                        send(json!({"jsonrpc":"2.0","id":99999,"result":{}}))?;
                        block("release");
                        return Ok(());
                    }
                    "block-init" => {
                        fs::write("blocked", "ready")?;
                        block("release");
                    }
                    "server-request" => {
                        send(
                            json!({"jsonrpc":"2.0","id":"sampling","method":"sampling/createMessage","params":{}}),
                        )?;
                        send(json!({"jsonrpc":"2.0","id":"ping","method":"ping"}))?;
                    }
                    _ => {}
                }
                json!({"protocolVersion":if mode == "bad-version" { "unknown" } else { "2025-11-25" },"capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}})
            }
            Some("notifications/initialized") => {
                initialized = true;
                continue;
            }
            Some("tools/list") => {
                assert!(
                    initialized,
                    "catalogue must follow initialized notification"
                );
                if mode == "bad-catalogue" {
                    json!({"tools":[{"name":"broken"}]})
                } else if request["params"]["cursor"] == "page-two" {
                    json!({"tools":[{"name":"other-tool","inputSchema":{"type":"object"}}]})
                } else {
                    json!({"tools":[{"name":"echo","description":"fixture echo","inputSchema":{"type":"object"}}],"nextCursor":"page-two"})
                }
            }
            Some("tools/call") => {
                fs::write("called", "ready")?;
                match mode.as_str() {
                    "exit-call" => return Ok(()),
                    "descendant-exit" => {
                        let child = std::process::Command::new(std::env::current_exe()?)
                            .arg("descendant")
                            .spawn()?;
                        fs::write("descendant-pid", child.id().to_string())?;
                        block("descendant-ready");
                        return Ok(());
                    }
                    "wait" => {
                        block("release");
                        fs::write("effect", "committed")?;
                    }
                    "rpc-error" => {
                        send(
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32099,"message":"private-server-secret","data":"private-server-secret"}}),
                        )?;
                        continue;
                    }
                    "bad-call" => {
                        println!("private malformed response");
                        block("release");
                        return Ok(());
                    }
                    "bad-result" => {
                        send(json!({"jsonrpc":"2.0","id":id,"result":{"content":"not an array"}}))?;
                        continue;
                    }
                    "frame-boundary" => {
                        let size = request["params"]["arguments"]["bytes"]
                            .as_u64()
                            .ok_or("missing frame size")?;
                        let mut response =
                            json!({"jsonrpc":"2.0","id":id,"result":{"content":[],"padding":""}});
                        let overhead = serde_json::to_vec(&response)?.len() + 1;
                        assert!((overhead as u64..=2 * 1024 * 1024).contains(&size));
                        response["result"]["padding"] = "x".repeat(size as usize - overhead).into();
                        send(response)?;
                        continue;
                    }
                    "oversized-call" => {
                        io::stdout().write_all(&vec![b'x'; 1024 * 1024 + 1])?;
                        io::stdout().flush()?;
                        block("release");
                        return Ok(());
                    }
                    _ => {}
                }
                json!({"content":[{"type":"text","text":"fixture result"}],"isError":request["params"]["arguments"]["isError"] == true,"structuredContent":{
                    "arguments":request["params"]["arguments"],
                    "directory":std::env::current_dir()?,
                    "argv":std::env::args().skip(2).collect::<Vec<_>>(),
                    "environment":std::env::vars().collect::<std::collections::BTreeMap<_, _>>()
                }})
            }
            None => {
                if id == "sampling" {
                    assert_eq!(request["error"]["code"], -32601);
                } else if id == "ping" {
                    assert_eq!(request["result"], json!({}));
                } else {
                    return Err("unexpected client response".into());
                }
                fs::write(
                    format!("answered-{}", id.as_str().ok_or("string ID")?),
                    "ready",
                )?;
                continue;
            }
            _ => return Err("unexpected client method".into()),
        };
        let response = json!({"jsonrpc":"2.0","id":id,"result":result});
        if mode == "reorder" && request["method"] == "tools/call" {
            queued.push(response);
            if queued.len() == 4 {
                for response in queued.drain(..).rev() {
                    send(response)?;
                }
            }
        } else {
            send(response)?;
        }
        if (mode == "blocked-input" || mode == "closed-input")
            && request["params"]["cursor"] == "page-two"
        {
            fs::write("blocked", "ready")?;
            if mode == "closed-input" {
                rustix::stdio::dup2_stdin(fs::File::open("/dev/null")?)?;
            }
            block("release");
        }
    }
    Ok(())
}

fn send(response: Value) -> io::Result<()> {
    writeln!(io::stdout(), "{response}")?;
    io::stdout().flush()
}

fn block(path: &str) {
    for _ in 0..6000 {
        if Path::new(path).exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
