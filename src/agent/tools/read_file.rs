use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::json;

use super::context::ToolContext;
use super::file_helpers::{MAX_RESULT_CHARS, shell_quote, truncate_chars, validate_path};
const DEFAULT_READ_LIMIT: u64 = 2_000;
const MAX_READ_LINES: u64 = 2_000;
const FILE_TIMEOUT_SECONDS: u64 = 60;
#[derive(Clone)]
pub struct ReadFileTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct ReadFileArgs {
    path: String,
    #[serde(default = "default_offset")]
    offset: u64,
    #[serde(default = "default_read_limit")]
    limit: u64,
}

fn default_offset() -> u64 {
    1
}

fn default_read_limit() -> u64 {
    DEFAULT_READ_LIMIT
}

impl ReadFileTool {
    pub fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for ReadFileTool {
    const NAME: &'static str = "read_file";

    type Args = ReadFileArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        if self.context.sandbox().is_enabled() {
            concat!(
                "Read a text file in the sandbox workspace with line numbers and pagination. ",
                "Use this instead of cat, head, or tail in terminal. Output uses LINE|CONTENT. ",
                "Use offset and limit for large files. Results exceeding about 100K characters ",
                "are truncated on a line boundary with a next offset. Images and binary files ",
                "cannot be read."
            )
            .to_owned()
        } else {
            "The configured terminal sandbox is disabled and cannot read files.".to_owned()
        }
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Non-empty path to a text file, relative to the workspace."
                },
                "offset": {
                    "type": "integer",
                    "description": "Line number to start reading from (1-indexed).",
                    "default": 1,
                    "minimum": 1
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to read.",
                    "default": DEFAULT_READ_LIMIT,
                    "minimum": 1,
                    "maximum": MAX_READ_LINES
                }
            },
            "required": ["path"]
        })
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        validate_path(Self::NAME, &args.path)
            .map(|path| Touches::Reads(Scope::Paths(vec![self.context.workspace_scope(path)])))
            .unwrap_or_default()
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: ReadFileArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        let path = validate_path(Self::NAME, &args.path).map_err(ToolExecutionError::other)?;
        if args.offset == 0 {
            return Err(ToolExecutionError::other("offset must be at least 1"));
        }
        if args.limit == 0 || args.limit > MAX_READ_LINES {
            return Err(ToolExecutionError::other(format!(
                "limit must be between 1 and {MAX_READ_LINES}"
            )));
        }

        let end = args
            .offset
            .checked_add(args.limit - 1)
            .ok_or_else(|| ToolExecutionError::other("offset and limit exceed supported range"))?;
        let invocation = self.context.new_sandbox_invocation();
        let request = self
            .context
            .sandbox_request(
                format!("sed -n {},{}p -- {}", args.offset, end, shell_quote(&path)),
                Some(FILE_TIMEOUT_SECONDS),
            )
            .await
            .map_err(tool_error)?;
        let output = self
            .context
            .sandbox()
            .execute(&invocation, request)
            .await
            .map_err(tool_error)?;

        if output.status != Some(0) || output.timed_out {
            let detail = output.stderr.trim();
            let detail = if detail.is_empty() {
                "no stderr"
            } else {
                detail
            };
            return Err(ToolExecutionError::other(format!(
                "read_file: command failed{}: {}",
                if output.timed_out { " (timed out)" } else { "" },
                truncate_chars(detail, 500)
            )));
        }

        Ok(number_output(args.offset, &output.stdout))
    }
}

fn number_output(offset: u64, stdout: &str) -> String {
    let lines: Vec<String> = stdout
        .lines()
        .enumerate()
        .map(|(index, line)| format!("{}|{line}", offset + index as u64))
        .collect();
    if lines.is_empty() {
        return "(empty file)".into();
    }

    let mut chars = 0;
    let mut kept = 0;
    for line in &lines {
        let line_chars = line.chars().count() + 1;
        if chars + line_chars > MAX_RESULT_CHARS {
            break;
        }
        chars += line_chars;
        kept += 1;
    }
    if kept == lines.len() {
        return lines.join("\n");
    }

    kept = kept.max(1);
    let next_offset = offset + kept as u64;
    let body = format!(
        "[read truncated at {MAX_RESULT_CHARS} chars; continue with offset={next_offset}]\n{}",
        lines[..kept].join("\n")
    );
    truncate_chars(&body, MAX_RESULT_CHARS)
}

fn tool_error(error: anyhow::Error) -> ToolExecutionError {
    ToolExecutionError::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_safe_relative_paths() {
        assert_eq!(
            validate_path("read_file", "src/main.rs").unwrap(),
            "src/main.rs"
        );
        assert_eq!(
            validate_path("read_file", "a file's name.txt").unwrap(),
            "a file's name.txt"
        );
    }

    #[test]
    fn rejects_unsafe_or_binary_paths() {
        for path in [
            "",
            ".",
            "/etc/passwd",
            "../secret",
            "src/../secret",
            "logo.PNG",
        ] {
            assert!(validate_path("read_file", path).is_err(), "{path}");
        }
    }

    #[test]
    fn quotes_paths_for_posix_shells() {
        assert_eq!(shell_quote("src/a b.rs"), "'src/a b.rs'");
        assert_eq!(shell_quote("src/it's.rs"), "'src/it'\"'\"'s.rs'");
        assert_eq!(
            format!("sed -n {},{}p -- {}", 4, 7, shell_quote("src/a b.rs")),
            "sed -n 4,7p -- 'src/a b.rs'"
        );
    }

    #[test]
    fn numbers_output_from_requested_offset() {
        assert_eq!(number_output(7, "first\nsecond\n"), "7|first\n8|second");
        assert_eq!(number_output(1, ""), "(empty file)");
    }

    #[test]
    fn truncation_includes_a_continuation_offset() {
        let output = number_output(10, &format!("{}\nsecond", "x".repeat(MAX_RESULT_CHARS)));

        assert!(output.starts_with("[read truncated at 100000 chars; continue with offset=11]\n"));
        assert!(output.chars().count() <= MAX_RESULT_CHARS);
    }
}
