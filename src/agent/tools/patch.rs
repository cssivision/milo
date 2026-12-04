use std::collections::{HashMap, HashSet};

use base64::{Engine, engine::general_purpose::STANDARD};
use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use similar::TextDiff;

use super::{
    ToolContext,
    file_helpers::{shell_quote, truncate_chars, validate_path},
};
const FILE_TIMEOUT_SECONDS: u64 = 60;
const MAX_PATCH_OPERATIONS: usize = 128;
const MAX_FILE_BYTES: usize = 1_000_000;
const COMPLETED_MARKER: &str = "__MILO_PATCH_COMPLETED__";

#[derive(Clone)]
pub struct PatchTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct PatchArgs {
    input: String,
}

#[derive(Debug, Clone)]
enum Operation {
    Add {
        path: String,
        content: String,
        line: usize,
    },
    Delete {
        path: String,
        line: usize,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
        line: usize,
    },
}

#[derive(Debug, Clone)]
struct Hunk {
    context: Option<String>,
    old: Vec<String>,
    new: Vec<String>,
    eof: bool,
    line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileState {
    Missing,
    File(String),
}

#[derive(Debug, Clone)]
enum CommitOperation {
    Write {
        path: String,
        expected: FileState,
        content: String,
        line: usize,
    },
    Delete {
        path: String,
        expected: String,
        line: usize,
    },
    Move {
        from: String,
        to: String,
        expected: String,
        line: usize,
    },
}

#[derive(Debug, Serialize)]
struct PatchResult {
    operations: Vec<PatchOperationResult>,
    diff: String,
}

#[derive(Debug, Serialize)]
struct PatchOperationResult {
    path: String,
    status: &'static str,
    line: usize,
}

impl PatchTool {
    pub fn new(context: ToolContext) -> Self {
        Self { context }
    }

    async fn read_state(&self, path: &str) -> Result<FileState, ToolExecutionError> {
        let command = format!(
            "if [ -L {path} ]; then printf L; elif [ -f {path} ]; then printf F; base64 -w0 -- {path}; elif [ -e {path} ]; then printf X; else printf M; fi",
            path = shell_quote(path),
        );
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
                "patch: failed to read {path}{}: {}",
                if output.timed_out { " (timed out)" } else { "" },
                truncate_chars(output.stderr.trim(), 500)
            )));
        }
        let (kind, content) = output.stdout.split_at(1.min(output.stdout.len()));
        match kind {
            "M" => Ok(FileState::Missing),
            "F" => {
                let content = STANDARD.decode(content).map_err(|error| {
                    ToolExecutionError::other(format!(
                        "patch: invalid base64 while reading {path}: {error}"
                    ))
                })?;
                if content.len() > MAX_FILE_BYTES {
                    return Err(ToolExecutionError::other(format!(
                        "patch: {path} exceeds {MAX_FILE_BYTES} bytes"
                    )));
                }
                let content = String::from_utf8(content).map_err(|_| {
                    ToolExecutionError::other(format!("patch: {path} is not valid UTF-8 text"))
                })?;
                Ok(FileState::File(content))
            }
            "L" => Err(ToolExecutionError::other(format!(
                "patch: refusing symbolic link {path}"
            ))),
            "X" => Err(ToolExecutionError::other(format!(
                "patch: {path} is not a regular file"
            ))),
            _ => Err(ToolExecutionError::other(format!(
                "patch: invalid read result for {path}"
            ))),
        }
    }
}

impl Tool for PatchTool {
    const NAME: &'static str = "patch";
    type Args = PatchArgs;
    type Output = Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Apply a structured multi-file text patch to the controlled workspace. Read files before \
         editing so update hunks include current context. Input must contain exactly one complete \
         patch, for example:\n*** Begin Patch\n*** Update File: src/main.rs\n@@\n-old\n+new\n*** End Patch\n\
         Supported operations are Add File, Update File, Delete File, and Move to. Paths must be \
         relative text-file paths. The patch is fully validated before writes begin; if a hunk \
         does not match, read the file again instead of retrying the same patch."
        .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Complete patch from *** Begin Patch through *** End Patch."
                }
            },
            "required": ["input"]
        })
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        let paths = parse_patch(&args.input)
            .ok()
            .and_then(|operations| patch_paths(&operations).ok())
            .map(|paths| {
                paths
                    .into_iter()
                    .map(|path| self.context.workspace_scope(path))
                    .collect()
            })
            .unwrap_or_else(|| vec![self.context.workspace_scope(".")]);
        Touches::Writes(Scope::Paths(paths))
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: PatchArgs,
    ) -> Result<Self::Output, ToolExecutionError> {
        let operations = parse_patch(&args.input).map_err(ToolExecutionError::other)?;
        let paths = patch_paths(&operations).map_err(ToolExecutionError::other)?;
        let mut states = HashMap::new();
        for path in paths {
            states.insert(path.clone(), self.read_state(&path).await?);
        }
        let (commits, diff) =
            plan_operations(&operations, &mut states).map_err(ToolExecutionError::other)?;
        if commits.is_empty() {
            return Ok(json!(PatchResult {
                operations: Vec::new(),
                diff: String::new(),
            }));
        }

        let request = self
            .context
            .sandbox_request(commit_command(&commits), Some(FILE_TIMEOUT_SECONDS))
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        let output = self
            .context
            .sandbox()
            .execute(&self.context.new_sandbox_invocation(), request)
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        let operations = commit_results(
            &commits,
            &output.stdout,
            output.status == Some(0) && !output.timed_out,
            output.timed_out,
        );
        Ok(json!(PatchResult { operations, diff }))
    }
}

fn parse_patch(input: &str) -> Result<Vec<Operation>, String> {
    let input = unwrap_heredoc(input)?;
    let lines: Vec<&str> = input.lines().collect();
    if lines.first().map(|line| line.trim()) != Some("*** Begin Patch")
        || lines.last().map(|line| line.trim()) != Some("*** End Patch")
    {
        return Err(
            "patch: input must start with *** Begin Patch and end with *** End Patch".into(),
        );
    }

    let mut operations = Vec::new();
    let mut index = 1;
    while index + 1 < lines.len() {
        let line = lines[index].trim_start();
        let line_number = index + 1;
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            index += 1;
            let mut content = Vec::new();
            while index + 1 < lines.len() && !is_operation_header(lines[index]) {
                let line = lines[index];
                content.push(
                    line.strip_prefix('+')
                        .ok_or_else(|| {
                            format!("patch: line {} in Add File must start with +", index + 1)
                        })?
                        .to_owned(),
                );
                index += 1;
            }
            operations.push(Operation::Add {
                path: path.trim().to_owned(),
                content: lines_to_text(&content),
                line: line_number,
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            operations.push(Operation::Delete {
                path: path.trim().to_owned(),
                line: line_number,
            });
            index += 1;
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            index += 1;
            let mut move_to = None;
            if index + 1 < lines.len()
                && let Some(path) = lines[index].trim_start().strip_prefix("*** Move to: ")
            {
                move_to = Some(path.trim().to_owned());
                index += 1;
            }
            let mut hunks = Vec::new();
            while index + 1 < lines.len() && !is_operation_header(lines[index]) {
                let hunk_line = index + 1;
                let mut context = None;
                if let Some(value) = lines[index].trim_start().strip_prefix("@@") {
                    context = (!value.trim().is_empty()).then(|| value.trim().to_owned());
                    index += 1;
                }
                let mut old = Vec::new();
                let mut new = Vec::new();
                let mut eof = false;
                while index + 1 < lines.len()
                    && !is_operation_header(lines[index])
                    && !lines[index].trim_start().starts_with("@@")
                {
                    if lines[index].trim() == "*** End of File" {
                        eof = true;
                        index += 1;
                        break;
                    }
                    let line = lines[index];
                    let (old_line, new_line) = match line.chars().next() {
                        Some(' ') => (Some(line[1..].to_owned()), Some(line[1..].to_owned())),
                        Some('-') => (Some(line[1..].to_owned()), None),
                        Some('+') => (None, Some(line[1..].to_owned())),
                        None => (Some(String::new()), Some(String::new())),
                        _ => {
                            return Err(format!(
                                "patch: invalid hunk line {} (expected space, +, or -)",
                                index + 1
                            ));
                        }
                    };
                    if let Some(line) = old_line {
                        old.push(line);
                    }
                    if let Some(line) = new_line {
                        new.push(line);
                    }
                    index += 1;
                }
                if old.is_empty() && new.is_empty() {
                    return Err(format!("patch: empty update hunk at line {hunk_line}"));
                }
                hunks.push(Hunk {
                    context,
                    old,
                    new,
                    eof,
                    line: hunk_line,
                });
            }
            if hunks.is_empty() {
                return Err(format!(
                    "patch: Update File at line {line_number} has no hunks"
                ));
            }
            operations.push(Operation::Update {
                path: path.trim().to_owned(),
                move_to,
                hunks,
                line: line_number,
            });
        } else {
            return Err(format!(
                "patch: unknown operation at line {line_number}: {line}"
            ));
        }
        if operations.len() > MAX_PATCH_OPERATIONS {
            return Err(format!("patch: exceeds {MAX_PATCH_OPERATIONS} operations"));
        }
    }
    Ok(operations)
}

fn unwrap_heredoc(input: &str) -> Result<&str, String> {
    let trimmed = input.trim();
    let Some(marker) = trimmed
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("<<"))
    else {
        return Ok(trimmed);
    };
    let marker = marker.trim().trim_matches(['\'', '"']);
    if marker.is_empty() {
        return Err("patch: heredoc marker cannot be empty".into());
    }
    let start = trimmed.find('\n').ok_or("patch: missing heredoc body")? + 1;
    let end = trimmed
        .rfind(&format!("\n{marker}"))
        .ok_or("patch: missing heredoc terminator")?;
    if trimmed[end + marker.len() + 1..].trim().is_empty() {
        Ok(&trimmed[start..end])
    } else {
        Err("patch: unexpected text after heredoc terminator".into())
    }
}

fn is_operation_header(line: &str) -> bool {
    matches!(
        line.trim_start(),
        line if line.starts_with("*** Add File: ")
            || line.starts_with("*** Delete File: ")
            || line.starts_with("*** Update File: ")
    )
}

fn lines_to_text(lines: &[String]) -> String {
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

fn patch_paths(operations: &[Operation]) -> Result<HashSet<String>, String> {
    let mut paths = HashSet::new();
    for operation in operations {
        let (path, move_to) = match operation {
            Operation::Add { path, .. } | Operation::Delete { path, .. } => (path, None),
            Operation::Update { path, move_to, .. } => (path, move_to.as_ref()),
        };
        paths.insert(validate_path(PatchTool::NAME, path)?);
        if let Some(path) = move_to {
            paths.insert(validate_path(PatchTool::NAME, path)?);
        }
    }
    Ok(paths)
}

fn plan_operations(
    operations: &[Operation],
    states: &mut HashMap<String, FileState>,
) -> Result<(Vec<CommitOperation>, String), String> {
    let mut commits = Vec::new();
    let mut diff = String::new();
    for operation in operations {
        match operation {
            Operation::Add {
                path,
                content,
                line,
            } => {
                let path = validate_path(PatchTool::NAME, path)?;
                if !matches!(states.get(&path), Some(FileState::Missing)) {
                    return Err(format!(
                        "patch: Add File at line {line} already exists: {path}"
                    ));
                }
                commits.push(CommitOperation::Write {
                    path: path.clone(),
                    expected: FileState::Missing,
                    content: content.clone(),
                    line: *line,
                });
                diff.push_str(&unified_diff(&path, "", content));
                states.insert(path, FileState::File(content.clone()));
            }
            Operation::Delete { path, line } => {
                let path = validate_path(PatchTool::NAME, path)?;
                let FileState::File(content) = states
                    .get(&path)
                    .cloned()
                    .ok_or_else(|| format!("patch: missing state for {path}"))?
                else {
                    return Err(format!(
                        "patch: Delete File at line {line} does not exist: {path}"
                    ));
                };
                commits.push(CommitOperation::Delete {
                    path: path.clone(),
                    expected: content_hash(&content),
                    line: *line,
                });
                diff.push_str(&unified_diff(&path, &content, ""));
                states.insert(path, FileState::Missing);
            }
            Operation::Update {
                path,
                move_to,
                hunks,
                line,
            } => {
                let path = validate_path(PatchTool::NAME, path)?;
                let FileState::File(before) = states
                    .get(&path)
                    .cloned()
                    .ok_or_else(|| format!("patch: missing state for {path}"))?
                else {
                    return Err(format!(
                        "patch: Update File at line {line} does not exist: {path}"
                    ));
                };
                let after = apply_hunks(&before, hunks)?;
                if let Some(move_to) = move_to {
                    let move_to = validate_path(PatchTool::NAME, move_to)?;
                    if path == move_to {
                        return Err(format!("patch: Move to at line {line} has the same path"));
                    }
                    if !matches!(states.get(&move_to), Some(FileState::Missing)) {
                        return Err(format!(
                            "patch: Move to at line {line} already exists: {move_to}"
                        ));
                    }
                    if before != after {
                        commits.push(CommitOperation::Write {
                            path: path.clone(),
                            expected: FileState::File(before.clone()),
                            content: after.clone(),
                            line: *line,
                        });
                    }
                    commits.push(CommitOperation::Move {
                        from: path.clone(),
                        to: move_to.clone(),
                        expected: content_hash(&after),
                        line: *line,
                    });
                    diff.push_str(&unified_diff(&path, &before, ""));
                    diff.push_str(&unified_diff(&move_to, "", &after));
                    states.insert(path, FileState::Missing);
                    states.insert(move_to, FileState::File(after));
                } else if before != after {
                    commits.push(CommitOperation::Write {
                        path: path.clone(),
                        expected: FileState::File(before.clone()),
                        content: after.clone(),
                        line: *line,
                    });
                    diff.push_str(&unified_diff(&path, &before, &after));
                    states.insert(path, FileState::File(after));
                }
            }
        }
    }
    Ok((commits, diff))
}

fn apply_hunks(source: &str, hunks: &[Hunk]) -> Result<String, String> {
    let crlf = source.contains("\r\n");
    let normalized = source.replace("\r\n", "\n");
    let mut original: Vec<String> = normalized.split('\n').map(str::to_owned).collect();
    if original.last().is_some_and(String::is_empty) {
        original.pop();
    }
    let mut replacements = Vec::new();
    let mut line_index = 0;
    for hunk in hunks {
        let start = if let Some(context) = &hunk.context {
            find_sequence(&original, std::slice::from_ref(context), line_index, false)
                .map(|index| index + 1)
                .ok_or_else(|| format!("patch: hunk context at line {} was not found", hunk.line))?
        } else {
            line_index
        };
        if hunk.old.is_empty() {
            replacements.push((original.len(), 0, hunk.new.clone()));
            continue;
        }
        let mut old = hunk.old.clone();
        let mut new = hunk.new.clone();
        let mut index = find_sequence(&original, &old, start, hunk.eof);
        if index.is_none() && old.last().is_some_and(String::is_empty) {
            old.pop();
            if new.last().is_some_and(String::is_empty) {
                new.pop();
            }
            index = find_sequence(&original, &old, start, hunk.eof);
        }
        let index = index
            .ok_or_else(|| format!("patch: hunk at line {} does not match the file", hunk.line))?;
        replacements.push((index, old.len(), new));
        line_index = index + old.len();
    }
    replacements.sort_by_key(|(start, _, _)| *start);
    let mut lines = original;
    for (start, old_length, new_lines) in replacements.into_iter().rev() {
        lines.splice(start..start + old_length, new_lines);
    }
    let mut output = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    if crlf {
        output = output.replace('\n', "\r\n");
    }
    Ok(output)
}

fn find_sequence(lines: &[String], wanted: &[String], start: usize, eof: bool) -> Option<usize> {
    if wanted.is_empty() {
        return Some(start);
    }
    let last = lines.len().checked_sub(wanted.len())?;
    for normalize in [
        |value: &str| value.to_owned(),
        |value: &str| value.trim_end_matches(char::is_whitespace).to_owned(),
        |value: &str| value.trim_matches(char::is_whitespace).to_owned(),
        |value: &str| normalize_punctuation(value),
    ] {
        let expected: Vec<_> = wanted.iter().map(|line| normalize(line)).collect();
        let first = if eof { last } else { start };
        for index in first..=last {
            if expected
                .iter()
                .enumerate()
                .all(|(offset, line)| normalize(&lines[index + offset]) == *line)
            {
                return Some(index);
            }
        }
    }
    None
}

fn normalize_punctuation(value: &str) -> String {
    value
        .trim_matches(char::is_whitespace)
        .chars()
        .map(|character| match character {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}'..='\u{201b}' => '\'',
            '\u{201c}'..='\u{201f}' => '"',
            '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            _ => character,
        })
        .collect()
}

fn content_hash(content: &str) -> String {
    Sha256::digest(content.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unified_diff(path: &str, before: &str, after: &str) -> String {
    TextDiff::from_lines(before, after)
        .unified_diff()
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}

fn commit_path(commit: &CommitOperation) -> &str {
    match commit {
        CommitOperation::Write { path, .. } | CommitOperation::Delete { path, .. } => path,
        CommitOperation::Move { to, .. } => to,
    }
}

fn commit_line(commit: &CommitOperation) -> usize {
    match commit {
        CommitOperation::Write { line, .. }
        | CommitOperation::Delete { line, .. }
        | CommitOperation::Move { line, .. } => *line,
    }
}

fn commit_command(commits: &[CommitOperation]) -> String {
    let mut command = String::from(
        "set -eu\n\
         check_path() { p=$1; while [ \"$p\" != . ]; do [ ! -L \"$p\" ] || { echo \"patch: symbolic link: $p\" >&2; exit 1; }; p=$(dirname -- \"$p\"); done; }\n\
         check_hash() { p=$1; wanted=$2; check_path \"$p\"; [ -f \"$p\" ] && [ \"$(sha256sum -- \"$p\" | cut -d' ' -f1)\" = \"$wanted\" ] || { echo \"patch: file changed: $p\" >&2; exit 1; }; }\n",
    );
    for commit in commits {
        match commit {
            CommitOperation::Write {
                path,
                expected,
                content,
                ..
            } => {
                let path = shell_quote(path);
                match expected {
                    FileState::Missing => command.push_str(&format!(
                        "check_path {path}; [ ! -e {path} ] && [ ! -L {path} ] || {{ echo 'patch: file was created: {path}' >&2; exit 1; }};\n"
                    )),
                    FileState::File(content) => command.push_str(&format!(
                        "check_hash {path} {};\n",
                        shell_quote(&content_hash(content))
                    )),
                }
                command.push_str(&format!(
                    "dir=$(dirname -- {path}); mkdir -p -- \"$dir\"; check_path \"$dir\"; tmp=$(mktemp \"$dir/.milo-patch.XXXXXX\"); \
                     printf %s {} | base64 -d > \"$tmp\"; [ -e {path} ] && chmod --reference={path} \"$tmp\" || true; mv -f -- \"$tmp\" {path};\n",
                    shell_quote(&STANDARD.encode(content)),
                ));
            }
            CommitOperation::Delete { path, expected, .. } => {
                let path = shell_quote(path);
                command.push_str(&format!(
                    "check_hash {path} {}; rm -f -- {path};\n",
                    shell_quote(expected)
                ));
            }
            CommitOperation::Move {
                from, to, expected, ..
            } => {
                let from = shell_quote(from);
                let to = shell_quote(to);
                command.push_str(&format!(
                    "check_hash {from} {}; check_path {to}; [ ! -e {to} ] && [ ! -L {to} ] || {{ echo 'patch: move destination exists: {to}' >&2; exit 1; }}; \
                     dir=$(dirname -- {to}); mkdir -p -- \"$dir\"; check_path \"$dir\"; mv -- {from} {to};\n",
                    shell_quote(expected)
                ));
            }
        }
        command.push_str(&format!(
            "printf '%s\\n' {};\n",
            shell_quote(&format!(
                "{COMPLETED_MARKER}\t{}\t{}",
                commit_line(commit),
                STANDARD.encode(commit_path(commit))
            ))
        ));
    }
    command
}

fn commit_results(
    commits: &[CommitOperation],
    stdout: &str,
    completed: bool,
    timed_out: bool,
) -> Vec<PatchOperationResult> {
    let completed_count = stdout
        .lines()
        .filter(|line| line.starts_with(COMPLETED_MARKER))
        .count()
        .min(commits.len());
    commits
        .iter()
        .enumerate()
        .map(|(index, commit)| PatchOperationResult {
            path: commit_path(commit).to_owned(),
            status: if index < completed_count || completed {
                "completed"
            } else if index == completed_count {
                if timed_out { "unknown" } else { "failed" }
            } else {
                "skipped"
            },
            line: commit_line(commit),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_arguments_deserialize_input() {
        let args: PatchArgs = serde_json::from_value(json!({
            "input": "*** Begin Patch\n*** End Patch"
        }))
        .unwrap();
        assert_eq!(args.input, "*** Begin Patch\n*** End Patch");
    }

    #[test]
    fn parses_and_applies_multiple_hunks() {
        let operations = parse_patch(
            "*** Begin Patch\n*** Update File: src/main.rs\n@@ fn main() {\n-old\n+new\n }\n@@\n-old two\n+new two\n*** End Patch",
        )
        .unwrap();
        let Operation::Update { hunks, .. } = &operations[0] else {
            panic!("expected update");
        };
        assert_eq!(
            apply_hunks("fn main() {\nold\n}\nold two\n", hunks).unwrap(),
            "fn main() {\nnew\n}\nnew two\n"
        );
    }

    #[test]
    fn preflight_rejects_missing_hunk_without_changes() {
        let operations = parse_patch(
            "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-missing\n+new\n*** End Patch",
        )
        .unwrap();
        let mut states = HashMap::from([("src/main.rs".into(), FileState::File("old\n".into()))]);
        assert!(plan_operations(&operations, &mut states).is_err());
        assert_eq!(states["src/main.rs"], FileState::File("old\n".into()));
    }

    #[test]
    fn parses_heredoc_and_simulates_add_delete_and_move() {
        let operations = parse_patch(
            "<<'EOF'\n*** Begin Patch\n*** Add File: new.txt\n+new\n*** Update File: old.txt\n*** Move to: moved.txt\n@@\n-old\n+updated\n*** Delete File: delete.txt\n*** End Patch\nEOF",
        )
        .unwrap();
        let mut states = HashMap::from([
            ("new.txt".into(), FileState::Missing),
            ("old.txt".into(), FileState::File("old\n".into())),
            ("moved.txt".into(), FileState::Missing),
            ("delete.txt".into(), FileState::File("remove\n".into())),
        ]);
        let (commits, _) = plan_operations(&operations, &mut states).unwrap();
        assert_eq!(commits.len(), 4);
        assert_eq!(states["new.txt"], FileState::File("new\n".into()));
        assert_eq!(states["old.txt"], FileState::Missing);
        assert_eq!(states["moved.txt"], FileState::File("updated\n".into()));
        assert_eq!(states["delete.txt"], FileState::Missing);
    }

    #[test]
    fn hunk_failure_does_not_apply_an_earlier_replacement() {
        let hunks = vec![
            Hunk {
                context: None,
                old: vec!["one".into()],
                new: vec!["two".into()],
                eof: false,
                line: 1,
            },
            Hunk {
                context: None,
                old: vec!["missing".into()],
                new: vec!["three".into()],
                eof: false,
                line: 2,
            },
        ];
        assert!(apply_hunks("one\n", &hunks).is_err());
    }

    #[test]
    fn commit_command_checks_hash_and_uses_atomic_rename() {
        let command = commit_command(&[CommitOperation::Write {
            path: "a file.txt".into(),
            expected: FileState::File("old".into()),
            content: "new".into(),
            line: 1,
        }]);
        assert!(command.contains("mktemp"));
        assert!(command.contains("mv -f --"));
        assert!(command.contains("'a file.txt'"));
        assert!(command.contains("bmV3"));
        assert!(command.contains("sha256sum"));
    }

    #[test]
    fn commit_results_report_completed_failed_and_skipped_operations() {
        let commits = vec![
            CommitOperation::Delete {
                path: "one.txt".into(),
                expected: "hash".into(),
                line: 1,
            },
            CommitOperation::Delete {
                path: "two.txt".into(),
                expected: "hash".into(),
                line: 2,
            },
            CommitOperation::Delete {
                path: "three.txt".into(),
                expected: "hash".into(),
                line: 3,
            },
        ];
        let results = commit_results(
            &commits,
            &format!("{COMPLETED_MARKER}\t1\tb25lLnR4dA==\n"),
            false,
            false,
        );
        assert_eq!(results[0].status, "completed");
        assert_eq!(results[1].status, "failed");
        assert_eq!(results[2].status, "skipped");
    }
}
