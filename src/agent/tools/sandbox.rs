use std::sync::Arc;

use rig::tool::{Tool, ToolContext, ToolExecutionError};
use serde::Deserialize;
use serde_json::json;

use crate::{
    config::SandboxConfig,
    sandbox::{Sandbox, SandboxRequest},
};

#[derive(Clone)]
pub struct SandboxTool {
    sandbox: Arc<Sandbox>,
}

#[derive(Deserialize)]
pub struct SandboxToolArgs {
    program: String,
    #[serde(default)]
    args: Vec<String>,
}

impl SandboxTool {
    pub fn new(config: SandboxConfig) -> Self {
        Self {
            sandbox: Arc::new(Sandbox::new(config)),
        }
    }
}

impl Tool for SandboxTool {
    const NAME: &'static str = "sandbox_exec";

    type Args = SandboxToolArgs;
    type Output = serde_json::Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        if self.sandbox.is_enabled() {
            "Run an allowlisted command in an isolated Linux sandbox. Use only declared absolute program paths and argument shapes. The sandbox has no network and an empty temporary workspace."
                .to_owned()
        } else {
            "The local command sandbox is disabled and cannot execute commands.".to_owned()
        }
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "program": {
                    "type": "string",
                    "description": "An allowlisted absolute executable path."
                },
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Arguments matching the configured pattern exactly."
                }
            },
            "required": ["program"]
        })
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: SandboxToolArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        let output = self
            .sandbox
            .execute(SandboxRequest {
                program: args.program,
                args: args.args,
            })
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;

        Ok(serde_json::to_value(output)
            .map_err(|error| ToolExecutionError::other(error.to_string()))?)
    }
}
