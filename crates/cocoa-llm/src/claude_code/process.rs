//! One isolated CLI invocation per model request. Never send a second input.

use std::{
    io::{self, Write},
    process::Stdio,
    time::Duration,
};

use cocoa_core::{
    engine::ObservationSink,
    model::{ModelError, ModelResponse},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Take},
    process::{ChildStdout, Command},
};

use super::{
    ClaudeCode, ClaudeCodeOptions,
    protocol::{Generation, receipt, session_id},
    request::Plan,
};
use crate::{
    DECODER_BYTES,
    transport::{protocol, text},
};

const INITIALIZE: &[u8] = b"{\"type\":\"control_request\",\"request_id\":\"init\",\"request\":{\"subtype\":\"initialize\"}}\n";

pub(super) async fn run(
    options: &ClaudeCodeOptions,
    plan: Plan<'_>,
    observations: &ObservationSink,
) -> Result<ModelResponse, ModelError> {
    // Project instructions can contain private text and exceed the OS argument limit.
    let mut prompt = tempfile::NamedTempFile::new_in(&options.directory).map_err(transport)?;
    prompt
        .write_all(plan.instructions.as_bytes())
        .map_err(transport)?;
    let mut child = command(options, plan.parent)?
        .arg("--system-prompt-file")
        .arg(prompt.path())
        .spawn()
        .map_err(transport)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| protocol("missing CLI stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| protocol("missing CLI stdout"))?;
    let mut frames = Frames {
        reader: BufReader::new(stdout).take(DECODER_BYTES as u64 + 1),
        observations,
    };
    let exchange = async {
        let mut fork = None;
        if let Some(expected) = &plan.receipt {
            stdin.write_all(INITIALIZE).await.map_err(transport)?;
            let frame = frames.required().await?;
            let session = receipt(&frame, expected)?;
            if Some(session.as_str()) == plan.parent {
                return Err(protocol("Claude Code did not fork"));
            }
            fork = Some(session);
        }
        stdin.write_all(&plan.frame).await.map_err(transport)?;
        drop(stdin);
        let init = frames.required().await?;
        let session = session_id(&init)?;
        if init["type"] != "system"
            || init["subtype"] != "init"
            || init["model"] != options.model
            || init["tools"] != json!([ClaudeCode::TOOL])
            || Some(session) == plan.parent
            || fork.as_deref().is_some_and(|expected| expected != session)
        {
            return Err(protocol("unexpected Claude Code initialization"));
        }
        let mut generation = Generation::default();
        let decision = loop {
            let frame = frames.required().await?;
            if session_id(&frame)? != session || !frame["parent_tool_use_id"].is_null() {
                return Err(protocol("foreign Claude Code frame"));
            }
            match text(&frame, "type")? {
                "system" if frame["subtype"] == "status" && frame["status"] == "requesting" => {}
                "system"
                    if frame["subtype"] == "thinking_tokens"
                        && frame["user_message_uuid"] == plan.uuid => {}
                "assistant" if frame["error"].is_null() => {}
                "stream_event" => generation.accept(&frame["event"], &options.model)?,
                "result" => break generation.finish(options, &frame, &plan)?,
                _ => return Err(protocol("unexpected Claude Code frame")),
            }
        };
        if frames.next().await?.is_some() {
            return Err(protocol("extra Claude Code output"));
        }
        if !child.wait().await.map_err(transport)?.success() {
            return Err(ModelError::Transport {
                message: "Claude Code exited unsuccessfully".into(),
            });
        }
        Ok(decision)
    };
    tokio::time::timeout(Duration::from_secs(600), exchange)
        .await
        .map_err(|_| ModelError::Stalled)?
}

struct Frames<'a> {
    reader: Take<BufReader<ChildStdout>>,
    observations: &'a ObservationSink,
}

impl Frames<'_> {
    async fn required(&mut self) -> Result<Value, ModelError> {
        self.next()
            .await?
            .ok_or_else(|| protocol("incomplete Claude Code output"))
    }

    async fn next(&mut self) -> Result<Option<Value>, ModelError> {
        let mut line = Vec::new();
        loop {
            line.clear();
            while line.last() != Some(&b'\n') {
                let bytes = self.reader.fill_buf().await.map_err(transport)?;
                if bytes.is_empty() {
                    return if line.is_empty() {
                        Ok(None)
                    } else {
                        Err(protocol("truncated Claude Code output"))
                    };
                }
                self.observations.progress();
                let count = bytes
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(bytes.len(), |index| index + 1);
                line.extend_from_slice(&bytes[..count]);
                self.reader.consume(count);
                if self.reader.limit() == 0 {
                    return Err(protocol("oversized Claude Code output"));
                }
            }
            let frame: Value =
                serde_json::from_slice(&line).map_err(|_| protocol("invalid Claude Code JSON"))?;
            match text(&frame, "type")? {
                "command_lifecycle" | "attachment" => continue,
                "control_response"
                    if frame["response"]["subtype"] == "success"
                        && frame["response"]["request_id"] == "init" =>
                {
                    continue;
                }
                _ => return Ok(Some(frame)),
            }
        }
    }
}

fn command(options: &ClaudeCodeOptions, parent: Option<&str>) -> Result<Command, ModelError> {
    let helper = options
        .cocoa_executable
        .to_str()
        .ok_or_else(|| protocol("invalid helper path"))?;
    let hook = format!("'{}' claude-defer", helper.replace('\'', "'\\''"));
    let settings = json!({"hooks":{"PreToolUse":[{"matcher":ClaudeCode::TOOL,"hooks":[{"type":"command","command":hook}]}]}});
    let servers = json!({"mcpServers":{"cocoa":{"command":helper,"args":["claude-mcp"]}}});
    let mut command = Command::new(&options.executable);
    command
        .current_dir(&options.directory)
        .env_clear()
        .env("HOME", &options.directory)
        .env("TMPDIR", &options.directory)
        .env("CLAUDE_CONFIG_DIR", options.directory.join(".claude"))
        .envs([
            ("PATH", "/usr/bin:/bin"),
            ("DISABLE_TELEMETRY", "1"),
            ("DISABLE_ERROR_REPORTING", "1"),
            ("DISABLE_AUTOUPDATER", "1"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1"),
            ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
            ("CLAUDE_CODE_DISABLE_FILE_MENTIONS", "1"),
            ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
            ("DISABLE_AUTO_COMPACT", "1"),
            ("DISABLE_COMPACT", "1"),
            ("CLAUDE_CODE_TOTAL_TOKENS_REMINDER", "off"),
            ("ENABLE_TOOL_SEARCH", "false"),
            ("CLAUDE_CODE_MAX_RETRIES", "0"),
            ("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK", "1"),
            ("CLAUDE_CODE_NONSTREAMING_TIMEOUT_RETRIES", "0"),
            ("CLAUDE_CODE_DISABLE_REPLAYED_THINKING_PROBE", "1"),
            ("CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK", "1"),
            ("CLAUDE_CODE_RETRY_WATCHDOG", "0"),
        ])
        .args([
            "-p",
            "--model",
            &options.model,
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--tools",
            "",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--permission-mode",
            "dontAsk",
            "--max-turns",
            "1",
            "--system-prompt-snapshot",
            "off",
            "--mcp-config",
            &servers.to_string(),
            "--settings",
            &settings.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(parent) = parent {
        command.args(["--resume", parent, "--fork-session"]);
    }
    Ok(command)
}

fn transport(error: io::Error) -> ModelError {
    ModelError::Transport {
        message: format!("Claude Code I/O: {}", error.kind()),
    }
}
