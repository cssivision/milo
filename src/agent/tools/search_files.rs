use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::json;

use super::{
    ToolContext,
    file_helpers::{MAX_RESULT_CHARS, shell_quote, truncate_chars, validate_path},
};
const FILE_TIMEOUT_SECONDS: u64 = 60;
const DEFAULT_LIMIT: u64 = 100;
const MAX_LIMIT: u64 = 1_000;

#[derive(Clone)]
pub struct SearchFilesTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct SearchFilesArgs {
    pattern: String,
    #[serde(default = "default_target")]
    target: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default = "default_file_glob")]
    file_glob: String,
    #[serde(default = "default_limit")]
    limit: u64,
}

fn default_target() -> String {
    "content".into()
}
fn default_file_glob() -> String {
    "*".into()
}
fn default_limit() -> u64 {
    DEFAULT_LIMIT
}

impl SearchFilesTool {
    pub fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for SearchFilesTool {
    const NAME: &'static str = "search_files";
    type Args = SearchFilesArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Search text content or file names in the persistent sandbox workspace. Returns matching \
         paths (and line text for content searches), capped by limit; no matches is successful."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Literal text to search for." },
                "target": { "type": "string", "enum": ["content", "files"], "default": "content" },
                "path": { "type": "string", "description": "Optional relative directory to search." },
                "file_glob": { "type": "string", "default": "*", "description": "Shell-style file-name glob." },
                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT }
            },
            "required": ["pattern"]
        })
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        let path = args.path.as_deref().unwrap_or(".");
        validate_path(Self::NAME, path)
            .map(|path| Touches::Reads(Scope::Paths(vec![self.context.workspace_scope(path)])))
            .unwrap_or_default()
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: SearchFilesArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        if args.pattern.is_empty() {
            return Err(ToolExecutionError::other(
                "search_files: pattern cannot be empty",
            ));
        }
        if !(1..=MAX_LIMIT).contains(&args.limit) {
            return Err(ToolExecutionError::other(format!(
                "search_files: limit must be between 1 and {MAX_LIMIT}"
            )));
        }
        if args.target != "content" && args.target != "files" {
            return Err(ToolExecutionError::other(
                "search_files: target must be content or files",
            ));
        }
        let path = args
            .path
            .as_deref()
            .map(|path| validate_path(Self::NAME, path))
            .transpose()
            .map_err(ToolExecutionError::other)?
            .unwrap_or_else(|| ".".into());
        if args.file_glob.is_empty() || args.file_glob.contains('/') {
            return Err(ToolExecutionError::other(
                "search_files: file_glob must be a nonempty file-name glob",
            ));
        }
        let command = if args.target == "files" {
            format!(
                "find {path} -type f -name {glob} -print | grep -F -- {pattern} | head -n {limit}",
                path = shell_quote(&path),
                glob = shell_quote(&args.file_glob),
                pattern = shell_quote(&args.pattern),
                limit = args.limit,
            )
        } else {
            format!(
                "find {path} -type f -name {glob} -exec grep -I -nH -F -- {pattern} {{}} + | head -n {limit}",
                path = shell_quote(&path),
                glob = shell_quote(&args.file_glob),
                pattern = shell_quote(&args.pattern),
                limit = args.limit,
            )
        };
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
        if output.timed_out {
            return Err(ToolExecutionError::other("search_files: timed out"));
        }
        // grep uses status 1 for no matches. find/grep pipelines may preserve
        // it, so absence of stdout is the user-visible no-match semantic.
        if output.status != Some(0) && output.stdout.is_empty() && output.stderr.trim().is_empty() {
            return Ok("No matches found.".into());
        }
        if output.status != Some(0) && output.stdout.is_empty() {
            return Err(ToolExecutionError::other(format!(
                "search_files: failed: {}",
                truncate_chars(output.stderr.trim(), 500)
            )));
        }
        Ok(if output.stdout.is_empty() {
            "No matches found.".into()
        } else {
            truncate_chars(&output.stdout, MAX_RESULT_CHARS)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_defaults_match_the_documented_api() {
        let args: SearchFilesArgs = serde_json::from_value(json!({"pattern": "needle"})).unwrap();
        assert_eq!(args.target, "content");
        assert_eq!(args.file_glob, "*");
        assert_eq!(args.limit, DEFAULT_LIMIT);
    }
}
