use base64::{Engine, engine::general_purpose::STANDARD};
use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::json;

use super::{
    ToolContext,
    file_helpers::{shell_quote, truncate_chars, validate_path},
};
use crate::sandbox::SandboxRequest;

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
        let command = patch_command(&path, &args.old_string, &args.new_string, args.replace_all);
        let output = self
            .context
            .sandbox()
            .execute(
                &self.context.new_sandbox_invocation(),
                SandboxRequest {
                    command,
                    timeout: Some(FILE_TIMEOUT_SECONDS),
                },
            )
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        if output.status != Some(0) || output.timed_out {
            return Err(ToolExecutionError::other(format!(
                "patch: failed{}: {}",
                if output.timed_out { " (timed out)" } else { "" },
                truncate_chars(output.stderr.trim(), 500)
            )));
        }
        Ok(if output.stdout.is_empty() {
            format!("Patched {path}")
        } else {
            output.stdout
        })
    }
}

fn patch_command(path: &str, old_string: &str, new_string: &str, replace_all: bool) -> String {
    let script = r#"import base64,difflib,os,sys,tempfile
p,old,new,all_ = sys.argv[1:]
old=base64.b64decode(old).decode()
new=base64.b64decode(new).decode()
with open(p, encoding="utf-8", newline="") as f: before=f.read()
count=before.count(old)
if count == 0: raise SystemExit("old_string was not found")
if all_ != "1" and count != 1: raise SystemExit(f"old_string occurs {count} times; use replace_all")
after=before.replace(old,new) if all_ == "1" else before.replace(old,new,1)
directory=os.path.dirname(p) or "."
fd,tmp=tempfile.mkstemp(prefix=".milo-patch.",dir=directory,text=True)
try:
 with os.fdopen(fd,"w",encoding="utf-8",newline="") as f: f.write(after)
 os.replace(tmp,p)
except BaseException:
 try: os.unlink(tmp)
 except FileNotFoundError: pass
 raise
sys.stdout.writelines(difflib.unified_diff(before.splitlines(True),after.splitlines(True),fromfile=p,tofile=p))"#;
    format!(
        "python3 -c {script} {path} {old} {new} {all}",
        script = shell_quote(script),
        path = shell_quote(path),
        old = shell_quote(&STANDARD.encode(old_string)),
        new = shell_quote(&STANDARD.encode(new_string)),
        all = if replace_all { "1" } else { "0" },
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
    fn patch_command_uses_exact_base64_arguments_and_unified_diff() {
        let command = patch_command("a file.txt", "old", "new", true);
        assert!(command.contains("difflib.unified_diff"));
        assert!(command.contains("'a file.txt'"));
        assert!(command.contains("b2xk"));
        assert!(command.ends_with(" 1"));
    }
}
