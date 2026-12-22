//! A resumed receipt precedes the user frame. Only the subsequent generation
//! and its matching result can produce a decision.

use cocoa_core::{
    execution::Cell,
    model::{ModelAction, ModelError, ModelResponse},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ClaudeCode, ClaudeCodeOptions, request};
use crate::transport::{identifier, protocol, text};

pub(super) fn session_id(frame: &Value) -> Result<&str, ModelError> {
    let id = identifier(frame, "session_id")?;
    if id.len() != 36
        || !id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
    {
        return Err(protocol("invalid Claude Code session ID"));
    }
    Ok(id)
}

pub(super) fn receipt(frame: &Value, expected: &Value) -> Result<String, ModelError> {
    if !successful(frame)
        || frame["stop_reason"] != "tool_deferred"
        || frame["deferred_tool_use"] != *expected
    {
        return Err(protocol("deferred receipt mismatch"));
    }
    Ok(session_id(frame)?.into())
}

#[derive(Default)]
pub(super) struct Generation {
    phase: Phase,
    message_id: String,
    index: u64,
    answer: String,
    last_text_start: usize,
    proposal: Option<Proposal>,
    usage: Value,
}

#[derive(Default)]
enum Phase {
    #[default]
    Start,
    BetweenBlocks,
    Thinking,
    SignedThinking,
    RedactedThinking,
    Text,
    Tool {
        id: String,
        arguments: String,
    },
    Terminal,
    Stopped,
}

struct Proposal {
    id: String,
    cells: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    cells: Vec<String>,
}

impl Generation {
    pub fn accept(&mut self, event: &Value, model: &str) -> Result<(), ModelError> {
        let kind = text(event, "type")?;
        if kind.starts_with("content_block_") && event["index"] != self.index {
            return Err(protocol("unexpected Claude Code block index"));
        }
        let block = &event["content_block"];
        let delta = &event["delta"];
        match (&mut self.phase, kind) {
            (Phase::Start, "message_start") => {
                let message = &event["message"];
                self.message_id = identifier(message, "id")?.into();
                if message["role"] != "assistant"
                    || message["model"] != model
                    || message["content"] != json!([])
                    || !message["stop_reason"].is_null()
                {
                    return Err(protocol("invalid Claude Code message start"));
                }
                // The CLI fills missing counters with zeros and carries the initial
                // output estimate forward. Only the native delta can finalize it.
                self.usage = input_usage(&message["usage"]);
                self.phase = Phase::BetweenBlocks;
            }
            (Phase::BetweenBlocks, "content_block_start") if self.index < 1024 => {
                self.phase = match text(block, "type")? {
                    "thinking" if block["thinking"].is_string() => match block.get("signature") {
                        None => Phase::Thinking,
                        Some(Value::String(signature)) if signature.is_empty() => Phase::Thinking,
                        Some(Value::String(_)) => Phase::SignedThinking,
                        _ => return Err(protocol("invalid thinking signature")),
                    },
                    "redacted_thinking" if !text(block, "data")?.is_empty() => {
                        Phase::RedactedThinking
                    }
                    "text" if block["text"] == "" => {
                        self.last_text_start = self.answer.len();
                        Phase::Text
                    }
                    "tool_use"
                        if self.proposal.is_none()
                            && block["name"] == ClaudeCode::TOOL
                            && block["input"] == json!({}) =>
                    {
                        Phase::Tool {
                            id: identifier(block, "id")?.into(),
                            arguments: String::new(),
                        }
                    }
                    _ => return Err(protocol("unexpected Claude Code block")),
                };
            }
            // Claude Code retains the signed content for replay. Cocoa only needs its framing.
            (Phase::Thinking, "content_block_delta")
                if delta["type"] == "thinking_delta" && delta["thinking"].is_string() => {}
            (Phase::Thinking | Phase::SignedThinking, "content_block_delta")
                if delta["type"] == "signature_delta" && !text(delta, "signature")?.is_empty() =>
            {
                self.phase = Phase::SignedThinking;
            }
            (Phase::Text, "content_block_delta") if delta["type"] == "text_delta" => {
                self.answer.push_str(text(delta, "text")?)
            }
            (Phase::Tool { arguments, .. }, "content_block_delta")
                if delta["type"] == "input_json_delta" =>
            {
                arguments.push_str(text(delta, "partial_json")?)
            }
            (
                Phase::SignedThinking | Phase::RedactedThinking | Phase::Text | Phase::Tool { .. },
                "content_block_stop",
            ) => {
                if let Phase::Tool { id, arguments } =
                    std::mem::replace(&mut self.phase, Phase::BetweenBlocks)
                {
                    let Arguments { cells } = serde_json::from_str(&arguments)
                        .map_err(|_| protocol("invalid proposal arguments"))?;
                    if !(1..=ClaudeCode::CELLS_MAX).contains(&cells.len())
                        || cells.iter().any(|code| code.trim().is_empty())
                    {
                        return Err(protocol("invalid proposal cells"));
                    }
                    self.proposal = Some(Proposal { id, cells });
                }
                self.index += 1;
            }
            (Phase::BetweenBlocks, "message_delta") => {
                match (text(delta, "stop_reason")?, &self.proposal) {
                    ("end_turn", None) if !self.answer.trim().is_empty() => {}
                    ("tool_use", Some(_)) => {}
                    _ => return Err(protocol("incomplete Claude Code decision")),
                }
                for field in INPUT_COUNTERS {
                    if let Some(value) = event["usage"].get(field) {
                        self.usage[field] = value.clone();
                    }
                }
                self.usage["output_tokens"] = event["usage"]["output_tokens"].clone();
                self.phase = Phase::Terminal;
            }
            (Phase::Terminal, "message_stop") => self.phase = Phase::Stopped,
            _ => return Err(protocol("unexpected Claude Code stream event")),
        }
        Ok(())
    }

    pub fn finish(
        self,
        options: &ClaudeCodeOptions,
        frame: &Value,
        plan: &request::Plan<'_>,
    ) -> Result<ModelResponse, ModelError> {
        if !matches!(self.phase, Phase::Stopped)
            || !successful(frame)
            || frame["user_message_uuids"] != json!([plan.uuid])
        {
            return Err(protocol("unconfirmed Claude Code generation"));
        }
        let session = session_id(frame)?;
        // The CLI merges messages with the same ID across intervening user input.
        if plan
            .committed()
            .any(|handle| handle["message_id"] == self.message_id)
        {
            return Err(protocol("reused Claude Code message ID"));
        }
        let (action, call) = match self.proposal {
            Some(Proposal { id, cells }) => {
                // The CLI drops repeated tool IDs from replay, including their results.
                if plan.committed().any(|handle| handle["call"] == id) {
                    return Err(protocol("reused Claude Code tool ID"));
                }
                if frame["stop_reason"] != "tool_deferred"
                    || frame["deferred_tool_use"]
                        != json!({"id":id,"name":ClaudeCode::TOOL,"input":{"cells":cells}})
                {
                    return Err(protocol("unconfirmed Claude Code proposal"));
                }
                let cells = cells.into_iter().map(|code| Cell { code }).collect();
                (ModelAction::Execute { cells }, Some(id))
            }
            None => {
                // The CLI confirms only the last text block, even when it streamed several.
                if frame["stop_reason"] != "end_turn"
                    || frame["result"] != self.answer[self.last_text_start..]
                    || !frame["deferred_tool_use"].is_null()
                {
                    return Err(protocol("unconfirmed Claude Code answer"));
                }
                (
                    ModelAction::Final {
                        answer: self.answer,
                    },
                    None,
                )
            }
        };
        Ok(ModelResponse {
            action,
            continuation: Some(request::continuation(
                options,
                session,
                &self.message_id,
                call.as_deref(),
            )),
            usage: if frame["usage"].is_null()
                || self.usage["input_tokens"].is_null()
                || self.usage["output_tokens"].is_null()
            {
                None
            } else {
                Some(crate::anthropic::usage(&self.usage)?)
            },
        })
    }
}

const INPUT_COUNTERS: [&str; 3] = [
    "input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

fn input_usage(usage: &Value) -> Value {
    let mut counts = json!({});
    for field in INPUT_COUNTERS {
        counts[field] = usage[field].clone();
    }
    counts
}

fn successful(frame: &Value) -> bool {
    frame["type"] == "result" && frame["subtype"] == "success" && frame["is_error"] == false
}
