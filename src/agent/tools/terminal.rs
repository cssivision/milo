use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::json;

use super::context::ToolContext;
#[derive(Clone)]
pub struct TerminalTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct TerminalArgs {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
}

impl TerminalTool {
    pub fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for TerminalTool {
    const NAME: &'static str = "terminal";

    type Args = TerminalArgs;
    type Output = serde_json::Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        if self.context.sandbox().is_enabled() {
            concat!(
                "Run a shell command in the sandbox workspace and return its output. Use for anything ",
                "the dedicated tools cannot cover; use read_file rather than cat, head, or tail to ",
                "inspect text files. Foreground only: the call waits for completion and ",
                "returns immediately when the command finishes. On timeout the process is killed and ",
                "any captured output is returned. The sandbox has no network; its writable overlay ",
                "workspace persists for this conversation only and never changes source_dir. Skills loaded ",
                "with skill_view are available at .milo/skills/<name>/."
            )
            .to_owned()
        } else {
            "The configured terminal sandbox is disabled and cannot execute commands.".to_owned()
        }
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute in the sandbox."
                },
                "timeout": {
                    "type": "integer",
                    "description": "Optional execution timeout in seconds."
                }
            },
            "required": ["command"]
        })
    }

    fn footprint(&self, _args: &Self::Args) -> Touches {
        // Commands can touch arbitrary workspace paths. Terminal is explicitly
        // configured as a parallel exception, so declare no overlapping scope.
        Touches::Reads(Scope::Paths(Vec::new()))
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: TerminalArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        if args.command.trim().is_empty() {
            return Err(ToolExecutionError::other("command cannot be empty"));
        }
        let invocation = self.context.new_sandbox_invocation();
        let request = self
            .context
            .sandbox_request(args.command, args.timeout)
            .await
            .map_err(tool_error)?;
        let output = self
            .context
            .sandbox()
            .execute(&invocation, request)
            .await
            .map_err(tool_error)?;
        serde_json::to_value(output).map_err(|error| ToolExecutionError::other(error.to_string()))
    }
}

fn tool_error(error: anyhow::Error) -> ToolExecutionError {
    ToolExecutionError::other(error.to_string())
}
