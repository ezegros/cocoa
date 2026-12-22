//! Only a committed decision can select a Claude Code parent.

use cocoa_core::{
    execution::Cell,
    model::{ModelAction, ModelError, ModelRequest, ProviderData},
    store::{Record, RecordKind},
};
use serde_json::{Value, json};

use super::{ClaudeCode, ClaudeCodeOptions, protocol::session_id};
use crate::transport::{REQUEST_BYTES, encode, identifier, protocol};

const PROVIDER: &str = "claude-code-v1";

pub(super) struct Plan<'a> {
    history: &'a [Record],
    pub parent: Option<&'a str>,
    pub receipt: Option<Value>,
    pub instructions: String,
    pub uuid: String,
    pub frame: Vec<u8>,
}

impl Plan<'_> {
    pub fn committed(&self) -> impl Iterator<Item = &Value> {
        self.history.iter().filter_map(|record| {
            let RecordKind::ModelCompleted { response, .. } = &record.kind else {
                return None;
            };
            let handle = response.continuation.as_ref()?;
            (handle.provider == PROVIDER).then_some(&handle.data)
        })
    }
}

pub(super) fn plan<'a>(
    options: &ClaudeCodeOptions,
    request: &'a ModelRequest,
) -> Result<Plan<'a>, ModelError> {
    let records = &request.context.records;
    let latest = records
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, record)| match &record.kind {
            RecordKind::ModelCompleted { response, .. } => Some((index, response)),
            _ => None,
        });
    let mut content = Vec::new();
    let mut parent = None;
    let mut receipt = None;
    let mut start = 0;
    if let Some((index, response)) = latest {
        let handle = response
            .continuation
            .as_ref()
            .filter(|handle| {
                handle.provider == PROVIDER
                    && handle.data["session"] == options.session_id
                    && handle.data["model"] == options.model
            })
            .ok_or_else(|| protocol("incompatible Claude Code parent"))?;
        parent = Some(session_id(&handle.data)?);
        start = index + 1;
        match &response.action {
            ModelAction::Execute { cells } => {
                let id = identifier(&handle.data, "call")?;
                let feedback = batch_feedback(request, index, cells)?;
                content.push(json!({"type":"tool_result","tool_use_id":id,"is_error":false,"content":feedback}));
                let codes: Vec<_> = cells.iter().map(|cell| &cell.code).collect();
                receipt = Some(json!({"id":id,"name":ClaudeCode::TOOL,"input":{"cells":codes}}));
            }
            ModelAction::Final { .. } if handle.data["call"].is_null() => {}
            _ => return Err(protocol("unexpected pending Claude Code call")),
        }
    } else if let Some(checkpoint) = crate::checkpoint_context(request)? {
        content.push(json!({"type":"text","text":checkpoint}));
    }
    for record in &records[start..] {
        match &record.kind {
            RecordKind::InputAccepted { input } => {
                crate::anthropic::append_input(&mut content, input)?
            }
            RecordKind::TurnCancelled { runtime } => {
                content.push(json!({"type":"text","text":crate::cancellation_notice(*runtime)}))
            }
            RecordKind::CellCompleted { .. } | RecordKind::CellStarted { .. }
                if receipt.is_none() =>
            {
                return Err(protocol("unexpected cell history"));
            }
            _ => {}
        }
    }
    if let Some(shared) = crate::shared_context(request.context.shared_update())? {
        content.push(json!({"type":"text","text":shared}));
    }
    if content.is_empty() {
        return Err(protocol("missing Claude Code input"));
    }
    // Even with --disable-slash-commands, the CLI interprets built-ins in the last text block.
    if content
        .iter()
        .rev()
        .find_map(|block| block["text"].as_str())
        .is_some_and(|text| text.trim_start().starts_with('/'))
    {
        content.push(json!({"type":"text","text":""}));
    }
    let instructions = crate::context_instructions(
        request,
        crate::execution_instructions(request, crate::Submission::Batch)?,
    );
    let uuid = input_uuid()?;
    let mut frame = encode(
        &json!({"type":"user","uuid":uuid,"parent_tool_use_id":null,"message":{"role":"user","content":content}}),
        REQUEST_BYTES - 1,
        "claude_input",
    )?;
    frame.push(b'\n');
    Ok(Plan {
        history: records,
        parent,
        receipt,
        instructions,
        uuid,
        frame,
    })
}

pub(super) fn continuation(
    options: &ClaudeCodeOptions,
    session: &str,
    message_id: &str,
    call: Option<&str>,
) -> ProviderData {
    ProviderData {
        provider: PROVIDER.into(),
        data: json!({
            "session": options.session_id,
            "model": options.model,
            "session_id": session,
            "message_id": message_id,
            "call": call,
        }),
    }
}

fn batch_feedback(
    request: &ModelRequest,
    proposal: usize,
    cells: &[Cell],
) -> Result<String, ModelError> {
    let records = &request.context.records;
    let mut model_id = None;
    let mut completed = 0;
    let mut output = String::new();
    for (index, record) in records.iter().enumerate().skip(proposal + 1) {
        let RecordKind::CellCompleted {
            model,
            cell,
            code,
            outcome,
        } = &record.kind
        else {
            continue;
        };
        if record.invocation != records[proposal].invocation
            || model_id.get_or_insert(*model) != model
            || *cell as usize != completed
            || cells
                .get(completed)
                .is_none_or(|expected| expected.code != *code)
        {
            return Err(protocol("mismatched deferred cell feedback"));
        }
        output.push_str(&format!("Cell {cell}: "));
        output.push_str(&crate::cell_feedback(request, index, outcome)?);
        output.push('\n');
        completed += 1;
    }
    if completed != cells.len() || !(1..=ClaudeCode::CELLS_MAX).contains(&completed) {
        return Err(protocol("incomplete deferred batch"));
    }
    let selected = crate::selected_cells(request, proposal)?;
    output.push_str(&format!("Selected cells for this input: {selected}."));
    Ok(output)
}

fn input_uuid() -> Result<String, ModelError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| protocol("cannot allocate input UUID"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}
