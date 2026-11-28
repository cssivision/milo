use base64::{Engine, engine::general_purpose::STANDARD};
use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::json;
use similar::TextDiff;

use super::{
    ToolContext,
    file_helpers::{shell_quote, truncate_chars, validate_path},
};
const FILE_TIMEOUT_SECONDS: u64 = 60;
const MAX_PATCH_TEXT_BYTES: usize = 1_000_000;

#[derive(Clone)]
pub struct PatchTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct PatchArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

impl PatchTool {
    pub fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for PatchTool {
    const NAME: &'static str = "patch";
    type Args = PatchArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Replace exact text in a sandbox workspace file and return a unified diff. By default \
         old_string must occur exactly once; set replace_all to replace every occurrence."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Relative text-file path." },
                "old_string": { "type": "string", "description": "Exact existing text." },
                "new_string": { "type": "string", "description": "Replacement text." },
                "replace_all": { "type": "boolean", "default": false }
            },
            "required": ["path", "old_string", "new_string"]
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
        args: PatchArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        let path = validate_path(Self::NAME, &args.path).map_err(ToolExecutionError::other)?;
        if args.old_string.is_empty() {
            return Err(ToolExecutionError::other(
                "patch: old_string cannot be empty",
            ));
        }
        if args.old_string.len() + args.new_string.len() > MAX_PATCH_TEXT_BYTES {
            return Err(ToolExecutionError::other(format!(
                "patch: replacement text exceeds {MAX_PATCH_TEXT_BYTES} bytes"
            )));
        }
        let before = self
            .context
            .sandbox_request(
                format!("cat -- {}", shell_quote(&path)),
                Some(FILE_TIMEOUT_SECONDS),
            )
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        let output = self
            .context
            .sandbox()
            .execute(&self.context.new_sandbox_invocation(), before)
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        if output.status != Some(0) || output.timed_out {
            return Err(ToolExecutionError::other(format!(
                "patch: failed to read {path}{}: {}",
                if output.timed_out { " (timed out)" } else { "" },
                truncate_chars(output.stderr.trim(), 500)
            )));
        }

        let before = output.stdout;
        let occurrences = before.match_indices(&args.old_string).count();
        if occurrences == 0 {
            return Err(ToolExecutionError::other("patch: old_string was not found"));
        }
        if !args.replace_all && occurrences != 1 {
            return Err(ToolExecutionError::other(format!(
                "patch: old_string occurs {occurrences} times; use replace_all"
            )));
        }

        let after = if args.replace_all {
            before.replace(&args.old_string, &args.new_string)
        } else {
            before.replacen(&args.old_string, &args.new_string, 1)
        };
        let request = self
            .context
            .sandbox_request(
                atomic_write_command(&path, &after),
                Some(FILE_TIMEOUT_SECONDS),
            )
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
                "patch: failed to write {path}{}: {}",
                if output.timed_out { " (timed out)" } else { "" },
                truncate_chars(output.stderr.trim(), 500)
            )));
        }

        let request = self
            .context
            .sandbox_request(
                format!("cat -- {}", shell_quote(&path)),
                Some(FILE_TIMEOUT_SECONDS),
            )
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
                "patch: failed to verify {path}{}: {}",
                if output.timed_out { " (timed out)" } else { "" },
                truncate_chars(output.stderr.trim(), 500)
            )));
        }
        if output.stdout != after {
            return Err(ToolExecutionError::other(format!(
                "patch: verification failed for {path}"
            )));
        }

        Ok(TextDiff::from_lines(&before, &after)
            .unified_diff()
            .header(&format!("a/{path}"), &format!("b/{path}"))
            .to_string())
    }
}

fn atomic_write_command(path: &str, content: &str) -> String {
    format!(
        "set -eu; path={path}; dir=$(dirname -- \"$path\"); \
         tmp=$(mktemp \"$dir/.milo-patch.XXXXXX\"); trap 'rm -f -- \"$tmp\"' EXIT; \
         printf %s {content} | base64 -d > \"$tmp\"; mv -f -- \"$tmp\" \"$path\"; trap - EXIT",
        path = shell_quote(path),
        content = shell_quote(&STANDARD.encode(content)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_arguments_deserialize_replace_all() {
        let args: PatchArgs = serde_json::from_value(json!({
            "path": "src/main.rs", "old_string": "one", "new_string": "two", "replace_all": true
        }))
        .unwrap();
        assert!(args.replace_all);
    }

    #[test]
    fn writes_a_base64_encoded_temp_file_then_renames_it() {
        let command = atomic_write_command("a file.txt", "new");
        assert!(command.contains("mktemp"));
        assert!(command.contains("mv -f --"));
        assert!(command.contains("'a file.txt'"));
        assert!(command.contains("bmV3"));
    }
}
