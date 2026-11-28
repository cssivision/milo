use base64::{Engine, engine::general_purpose::STANDARD};
use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::json;

use super::{
    ToolContext,
    file_helpers::{shell_quote, validate_path},
};
const FILE_TIMEOUT_SECONDS: u64 = 60;
const MAX_CONTENT_BYTES: usize = 1_000_000;

#[derive(Clone)]
pub struct WriteFileTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct WriteFileArgs {
    path: String,
    content: String,
}

impl WriteFileTool {
    pub fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for WriteFileTool {
    const NAME: &'static str = "write_file";
    type Args = WriteFileArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Atomically create or replace a UTF-8 text file in the persistent sandbox workspace. \
         The path must be relative to that workspace; changes never modify source_dir."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Relative text-file path." },
                "content": { "type": "string", "description": "Complete replacement file content." }
            },
            "required": ["path", "content"]
        })
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        validate_path(Self::NAME, &args.path)
            .map(|path| Touches::Writes(Scope::Paths(vec![self.context.workspace_scope(path)])))
            .unwrap_or_default()
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: WriteFileArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        let path = validate_path(Self::NAME, &args.path).map_err(ToolExecutionError::other)?;
        if args.content.len() > MAX_CONTENT_BYTES {
            return Err(ToolExecutionError::other(format!(
                "write_file: content exceeds {MAX_CONTENT_BYTES} bytes"
            )));
        }
        let command = write_command(&path, &args.content);
        let request = self
            .context
            .sandbox_request(command, Some(FILE_TIMEOUT_SECONDS))
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        let output = self
            .context
            .sandbox()
            .execute(&self.context.new_sandbox_invocation(), request)
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        if output.status != Some(0) || output.timed_out {
            return Err(ToolExecutionError::other(format!(
                "write_file: failed{}: {}",
                if output.timed_out { " (timed out)" } else { "" },
                output.stderr.trim()
            )));
        }
        Ok(format!("Wrote {path}"))
    }
}

fn write_command(path: &str, content: &str) -> String {
    let encoded = STANDARD.encode(content.as_bytes());
    format!(
        "set -eu; path={path}; dir=$(dirname -- \"$path\"); mkdir -p -- \"$dir\"; \
         tmp=$(mktemp \"$dir/.milo-write.XXXXXX\"); trap 'rm -f -- \"$tmp\"' EXIT; \
         printf %s {content} | base64 -d > \"$tmp\"; mv -f -- \"$tmp\" \"$path\"; trap - EXIT",
        path = shell_quote(path),
        content = shell_quote(&encoded),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_through_a_temp_file_and_renames_it() {
        let command = write_command("dir/it's.txt", "hello");
        assert!(command.contains("mktemp"));
        assert!(command.contains("mv -f --"));
        assert!(command.contains("'dir/it'\"'\"'s.txt'"));
        assert!(command.contains("aGVsbG8="));
    }
}
