//! Claude Code discovers a schema here. Only the engine may execute cells.

use std::io::{self, BufRead, Read, Write};

use cocoa_llm::ClaudeCode;
use serde_json::{Value, json};

pub fn serve() -> io::Result<()> {
    let mut input = io::stdin().lock().take(cocoa_llm::DECODER_BYTES as u64 + 1);
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        if input.limit() == 0 || line.last() != Some(&b'\n') {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let request: Value = serde_json::from_slice(&line)?;
        line.clear();
        let result = match request["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion":"2024-11-05", "capabilities":{"tools":{}},
                "serverInfo":{"name":"cocoa", "version":env!("CARGO_PKG_VERSION")}
            }),
            Some("notifications/initialized") => continue,
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools":[{
                "name":"propose",
                "description":"Propose one ordered batch of JavaScript cells for Cocoa to run. Each cell can reuse bindings from earlier cells. Use print(value) to return feedback.",
                "inputSchema":{
                    "type":"object", "additionalProperties":false, "required":["cells"],
                    "properties":{"cells":{"type":"array","minItems":1,"maxItems":ClaudeCode::CELLS_MAX,"items":{"type":"string","minLength":1}}}
                }
            }]}),
            // A tools/call means deferral failed. Never acknowledge execution.
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        writeln!(
            output,
            "{}",
            json!({"jsonrpc":"2.0","id":request["id"],"result":result})
        )?;
        output.flush()?;
    }
    Ok(())
}

pub fn defer() -> io::Result<()> {
    let mut input = io::stdin().lock().take(cocoa_llm::DECODER_BYTES as u64 + 1);
    let request: Value = serde_json::from_reader(&mut input)?;
    if input.limit() == 0
        || request["hook_event_name"] != "PreToolUse"
        || request["tool_name"] != ClaudeCode::TOOL
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"defer"}})
    )
}
