use std::{collections::HashMap, path::PathBuf, sync::Arc};

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::{
    agent::{profile::ProfileStore, skill::SkillStore},
    sandbox::{
        SandboxBackend, SandboxEnvProvider, SandboxFile, SandboxInvocationContext, SandboxRequest,
    },
};

/// Host-provided data shared by every tool in one agent conversation.
///
/// Like Hermes' tool context, this is the dependency-injection boundary for
/// tools. It intentionally contains only the sandbox capability for now;
/// future shared tool dependencies belong here rather than in concrete tools.
#[derive(Clone)]
pub struct ToolContext {
    sandbox: Arc<dyn SandboxBackend>,
    session_id: String,
    workspace_dir: Option<Arc<PathBuf>>,
    profile_store: Arc<dyn ProfileStore>,
    profile_key: String,
    skill_store: Arc<dyn SkillStore>,
    sandbox_env_provider: Option<Arc<dyn SandboxEnvProvider>>,
}

impl ToolContext {
    pub fn new(
        sandbox: Arc<dyn SandboxBackend>,
        session_id: String,
        workspace_dir: Option<PathBuf>,
        profile_store: Arc<dyn ProfileStore>,
        profile_key: String,
        skill_store: Arc<dyn SkillStore>,
        sandbox_env_provider: Option<Arc<dyn SandboxEnvProvider>>,
    ) -> Result<Self> {
        SandboxInvocationContext::new(session_id.clone(), workspace_dir.clone())?;
        Ok(Self {
            sandbox,
            session_id,
            workspace_dir: workspace_dir.map(Arc::new),
            profile_store,
            profile_key,
            skill_store,
            sandbox_env_provider,
        })
    }

    pub fn sandbox(&self) -> Arc<dyn SandboxBackend> {
        self.sandbox.clone()
    }

    pub fn profile_store(&self) -> Arc<dyn ProfileStore> {
        self.profile_store.clone()
    }

    pub fn profile_key(&self) -> String {
        self.profile_key.clone()
    }

    pub fn skill_store(&self) -> Arc<dyn SkillStore> {
        self.skill_store.clone()
    }

    /// The stable key that identifies this channel, sender, and conversation.
    pub fn session_key(&self) -> String {
        self.session_id.clone()
    }

    /// A stable virtual absolute path used only for Rig footprint comparison.
    pub fn workspace_scope(&self, path: impl AsRef<std::path::Path>) -> PathBuf {
        let key = self.workspace_dir.as_ref().map_or_else(
            || "default-workspace".to_owned(),
            |path| path.to_string_lossy().into_owned(),
        );
        scope_root("workspace", &key).join(path)
    }

    pub fn profile_scope(&self) -> PathBuf {
        scope_root("profile", &self.profile_key)
    }

    pub fn todo_scope(&self) -> PathBuf {
        scope_root("todo", &self.session_id)
    }

    /// Construct a fresh backend invocation context for one tool call while
    /// retaining the stable identity of its conversation.
    pub fn new_sandbox_invocation(&self) -> SandboxInvocationContext {
        SandboxInvocationContext::new(
            self.session_id.clone(),
            self.workspace_dir.as_deref().cloned(),
        )
        .expect("ToolContext validates its session identity at construction")
    }

    /// Resolve host-provided variables for one command and create its sandbox
    /// request. All built-in sandbox tools use this path.
    pub async fn sandbox_request(
        &self,
        command: impl Into<String>,
        timeout: Option<u64>,
    ) -> Result<SandboxRequest> {
        let command = command.into();
        let invocation = self.new_sandbox_invocation();
        let envs = match &self.sandbox_env_provider {
            Some(provider) => provider.envs(&invocation, &command).await?,
            None => HashMap::new(),
        };
        Ok(SandboxRequest {
            command,
            timeout,
            envs,
        })
    }

    pub async fn write_sandbox_files(
        &self,
        files: std::collections::HashMap<std::path::PathBuf, SandboxFile>,
    ) -> Result<()> {
        self.sandbox()
            .write_files(&self.new_sandbox_invocation(), files)
            .await
    }
}

fn scope_root(kind: &str, key: &str) -> PathBuf {
    let key = Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    PathBuf::from("/milo-tool-scope").join(kind).join(key)
}
