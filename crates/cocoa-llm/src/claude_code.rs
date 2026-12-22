//! Claude Code stream-JSON provider with deferred Cocoa execution.

mod process;
mod protocol;
mod request;

use std::path::PathBuf;

use async_trait::async_trait;
use cocoa_core::model::{ModelError, ModelProvider, ModelRequest, ModelResponse};
use tokio_util::sync::CancellationToken;

use crate::transport::protocol;

/// Trusted executables and a private, session-specific CLI working directory.
pub struct ClaudeCodeOptions {
    pub executable: PathBuf,
    pub cocoa_executable: PathBuf,
    pub directory: PathBuf,
    pub session_id: String,
    pub model: String,
}

/// One Cocoa session, with each decision made on a new CLI branch.
pub struct ClaudeCode {
    options: ClaudeCodeOptions,
}

impl ClaudeCode {
    /// The only tool the CLI may defer to Cocoa.
    pub const TOOL: &str = "mcp__cocoa__propose";
    /// Maximum number of ordered cells in one proposal.
    pub const CELLS_MAX: usize = crate::transport::CALLS;

    /// Bind a provider without starting Claude Code.
    ///
    /// # Errors
    /// Reject relative paths or missing session and model identifiers.
    pub fn new(options: ClaudeCodeOptions) -> Result<Self, ModelError> {
        if !options.executable.is_absolute()
            || !options.cocoa_executable.is_absolute()
            || !options.directory.is_absolute()
            || options.session_id.is_empty()
            || options.model.is_empty()
        {
            return Err(protocol("invalid Claude Code options"));
        }
        Ok(Self { options })
    }
}

#[async_trait]
impl ModelProvider for ClaudeCode {
    async fn respond(
        &self,
        request: ModelRequest,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        let plan = request::plan(&self.options, &request)?;
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(ModelError::Cancelled),
            result = process::run(&self.options, plan, &request.observations) => result,
        }
    }
}
