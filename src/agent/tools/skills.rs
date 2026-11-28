use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    agent::skill::{SkillFile, validate_skill_name},
    sandbox::SandboxFile,
};

use super::{ToolContext, Toolset};

const MIRROR_ROOT: &str = ".milo/skills";
const MATERIALIZE_ATTEMPTS: usize = 3;

pub struct SkillsToolset;

#[async_trait::async_trait]
impl Toolset for SkillsToolset {
    fn name(&self) -> &str {
        "skills"
    }

    async fn register(
        &self,
        builder: rig::agent::AgentBuilder,
        context: &ToolContext,
    ) -> anyhow::Result<rig::agent::AgentBuilder> {
        Ok(builder
            .tool(SkillsListTool::new(context.clone()))
            .tool(SkillViewTool::new(context.clone()))
            .tool(SkillManageTool::new(context.clone())))
    }
}

#[derive(Clone)]
pub struct SkillsListTool {
    context: ToolContext,
}

#[derive(Clone, Default, Deserialize)]
pub struct SkillsListArgs {}

impl SkillsListTool {
    fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for SkillsListTool {
    const NAME: &'static str = "skills_list";
    type Args = SkillsListArgs;
    type Output = Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "List available skills by name and description. Use skill_view to load a relevant skill's \
         instructions and files into the sandbox."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}, "required": []})
    }

    fn footprint(&self, _args: &Self::Args) -> Touches {
        Touches::Reads(Scope::Paths(vec![
            self.context.profile_scope().join("skills"),
        ]))
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        _args: SkillsListArgs,
    ) -> Result<Value, ToolExecutionError> {
        let skills = self
            .context
            .skill_store()
            .list(&self.context.profile_key())
            .map_err(tool_error)?;
        Ok(json!({"skills": skills.into_iter().map(|skill| json!({
            "name": skill.name,
            "description": skill.description,
        })).collect::<Vec<_>>() }))
    }
}

#[derive(Clone)]
pub struct SkillViewTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct SkillViewArgs {
    name: String,
    #[serde(default)]
    file_path: Option<String>,
}

impl SkillViewTool {
    fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for SkillViewTool {
    const NAME: &'static str = "skill_view";
    type Args = SkillViewArgs;
    type Output = Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Load a skill's instructions and linked files. Each call mirrors the full skill directory \
         into the sandbox workspace at .milo/skills/<name>/, so terminal commands can use its \
         scripts, templates, and binaries."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Skill name. Use skills_list first."},
                "file_path": {"type": "string", "description": "Optional relative linked file path."}
            },
            "required": ["name"]
        })
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        validate_skill_name(&args.name)
            .map(|()| {
                Touches::Writes(Scope::Paths(vec![
                    self.context
                        .workspace_scope(Path::new(MIRROR_ROOT).join(&args.name)),
                ]))
            })
            .unwrap_or_default()
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: SkillViewArgs,
    ) -> Result<Value, ToolExecutionError> {
        validate_skill_name(&args.name).map_err(tool_error)?;
        let skill = self
            .context
            .skill_store()
            .read(&self.context.profile_key(), &args.name)
            .map_err(tool_error)?
            .ok_or_else(|| {
                ToolExecutionError::other(format!("skill {:?} was not found", args.name))
            })?;
        let warning = materialize(&self.context, &skill.name, &skill.files).await;
        let file_path = args
            .file_path
            .as_deref()
            .map(validate_linked_path)
            .transpose()
            .map_err(tool_error)?;

        let (content, selected_path) = match file_path {
            Some(path) => {
                let file = skill.files.get(&path).ok_or_else(|| {
                    ToolExecutionError::other(format!(
                        "file {:?} was not found in skill {:?}",
                        path.display(),
                        skill.name
                    ))
                })?;
                (
                    String::from_utf8_lossy(&file.content).into_owned(),
                    Some(path),
                )
            }
            None => {
                let file = skill
                    .files
                    .get(Path::new("SKILL.md"))
                    .expect("SkillStore validates SKILL.md");
                (String::from_utf8_lossy(&file.content).into_owned(), None)
            }
        };
        let mut linked_files = skill
            .files
            .keys()
            .filter(|path| *path != Path::new("SKILL.md"))
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        linked_files.sort();
        let mut result = json!({
            "name": skill.name,
            "content": content,
            "linked_files": linked_files,
        });
        if let Some(path) = selected_path {
            result["file_path"] = json!(path.display().to_string());
        }
        if let Some(warning) = warning {
            result["warning"] = json!(warning);
        }
        Ok(result)
    }
}

#[derive(Clone)]
pub struct SkillManageTool {
    context: ToolContext,
}

#[derive(Deserialize)]
pub struct SkillManageArgs {
    action: SkillAction,
    name: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SkillAction {
    Create,
    Update,
    Delete,
}

impl SkillManageTool {
    fn new(context: ToolContext) -> Self {
        Self { context }
    }
}

impl Tool for SkillManageTool {
    const NAME: &'static str = "skill_manage";
    type Args = SkillManageArgs;
    type Output = Value;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Create, update, or delete your personal reusable skills. Skills are loaded only when \
         relevant through skill_view, not injected into every turn. Changes persist for your \
         profile and override same-named shared skills; call skill_view to refresh a sandbox mirror."
            .into()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["create", "update", "delete"]},
                "name": {"type": "string", "description": "Lowercase skill name, up to 64 characters."},
                "content": {"type": "string", "description": "Full SKILL.md content, required for create."},
                "description": {"type": "string", "description": "Update only: replace the frontmatter description."}
            },
            "required": ["action", "name"]
        })
    }

    fn footprint(&self, args: &Self::Args) -> Touches {
        validate_skill_name(&args.name)
            .map(|()| {
                Touches::Writes(Scope::Paths(vec![
                    self.context.profile_scope().join("skills").join(&args.name),
                ]))
            })
            .unwrap_or_default()
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: SkillManageArgs,
    ) -> Result<Value, ToolExecutionError> {
        validate_skill_name(&args.name).map_err(tool_error)?;
        let store = self.context.skill_store();
        let profile = self.context.profile_key();
        let action = match args.action {
            SkillAction::Create => {
                let content = args
                    .content
                    .as_deref()
                    .filter(|content| !content.trim().is_empty())
                    .ok_or_else(|| {
                        ToolExecutionError::other("create requires non-empty content")
                    })?;
                store
                    .create(&profile, &args.name, content)
                    .map_err(tool_error)?;
                "created"
            }
            SkillAction::Update => {
                store
                    .update(
                        &profile,
                        &args.name,
                        args.content.as_deref(),
                        args.description.as_deref(),
                    )
                    .map_err(tool_error)?;
                "updated"
            }
            SkillAction::Delete => {
                store.delete(&profile, &args.name).map_err(tool_error)?;
                "deleted"
            }
        };
        Ok(json!({"name": args.name, "action": action}))
    }
}

async fn materialize(
    context: &ToolContext,
    name: &str,
    files: &HashMap<PathBuf, SkillFile>,
) -> Option<String> {
    let mirror = PathBuf::from(MIRROR_ROOT).join(name);
    let files: HashMap<PathBuf, SandboxFile> = files
        .iter()
        .map(|(path, file)| {
            (
                mirror.join(path),
                SandboxFile {
                    content: file.content.clone(),
                    executable: file.executable,
                },
            )
        })
        .collect();
    for attempt in 1..=MATERIALIZE_ATTEMPTS {
        match context.write_sandbox_files(files.clone()).await {
            Ok(()) => return None,
            Err(error) if attempt == MATERIALIZE_ATTEMPTS => {
                return Some(format!(
                    "sandbox sync failed after {attempt} attempts: {error}; call skill_view again before running this skill"
                ));
            }
            Err(_) => sleep(Duration::from_millis(250 * attempt as u64)).await,
        }
    }
    unreachable!("materialization loop always returns")
}

fn validate_linked_path(path: &str) -> anyhow::Result<PathBuf> {
    let path = path.trim();
    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        anyhow::bail!("file_path must be a non-empty relative path inside the skill");
    }
    Ok(path.to_path_buf())
}

fn tool_error(error: impl std::fmt::Display) -> ToolExecutionError {
    ToolExecutionError::other(error.to_string())
}
