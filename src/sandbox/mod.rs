use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::config::SandboxConfig;

pub mod local;

#[async_trait]
/// Backend contract for executing sandboxed commands.
///
/// Implementations own their backend-specific configuration and isolation
/// policy. The invocation context is supplied per call for backends that need
/// host-provided execution metadata.
pub trait SandboxBackend: Send + Sync {
    /// Stable name used by the backend registry and `[sandbox].backend`.
    fn name(&self) -> &'static str;

    /// Whether this backend currently accepts command execution.
    fn is_enabled(&self) -> bool;

    /// Run one command synchronously and return its final output.
    async fn execute(
        &self,
        context: &SandboxInvocationContext,
        request: SandboxRequest,
    ) -> Result<SandboxOutput>;

    /// Materialize trusted host-owned files at relative paths in one session workspace.
    async fn write_files(
        &self,
        _context: &SandboxInvocationContext,
        _files: HashMap<PathBuf, SandboxFile>,
    ) -> Result<()> {
        bail!(
            "sandbox backend {} does not support workspace file writes",
            self.name()
        )
    }
}

/// Host-provided environment variables for one sandbox command.
///
/// The provider is resolved immediately before execution, scoped to a stable
/// invocation identity and command text. Backends receive only the resulting
/// map through [`SandboxRequest`].
#[async_trait]
pub trait SandboxEnvProvider: Send + Sync {
    async fn envs(
        &self,
        context: &SandboxInvocationContext,
        command: &str,
    ) -> Result<HashMap<String, String>>;
}

/// Stable identity for every tool invocation in one conversation.
///
/// Backends must treat this as opaque host-controlled data. In particular, it
/// must never be interpreted as a filesystem path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SandboxInvocationContext {
    session_id: String,
    workspace_dir: Option<PathBuf>,
}

impl SandboxInvocationContext {
    pub fn new(session_id: String, workspace_dir: Option<PathBuf>) -> Result<Self> {
        if session_id.is_empty() {
            bail!("sandbox session identity cannot be empty");
        }
        if workspace_dir
            .as_ref()
            .is_some_and(|path| !path.is_absolute() || !path.is_dir())
        {
            bail!("sandbox workspace directory must be an existing absolute directory");
        }
        Ok(Self {
            session_id,
            workspace_dir,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn workspace_dir(&self) -> Option<&Path> {
        self.workspace_dir.as_deref()
    }
}

#[derive(Debug, Clone)]
pub struct SandboxBackendConfig {
    pub raw: toml::Table,
    pub base_dir: PathBuf,
}

pub type SandboxBackendFactory =
    Arc<dyn Fn(SandboxBackendConfig) -> Result<Arc<dyn SandboxBackend>> + Send + Sync>;

#[derive(Default)]
pub struct SandboxBackendRegistry {
    factories: HashMap<String, SandboxBackendFactory>,
}

impl SandboxBackendRegistry {
    pub fn register<F>(&mut self, name: impl Into<String>, factory: F) -> Result<()>
    where
        F: Fn(SandboxBackendConfig) -> Result<Arc<dyn SandboxBackend>> + Send + Sync + 'static,
    {
        let name = name.into();
        if name.trim().is_empty() {
            bail!("sandbox backend name cannot be empty");
        }
        if self
            .factories
            .insert(name.clone(), Arc::new(factory))
            .is_some()
        {
            bail!("sandbox backend is already registered: {name}");
        }
        Ok(())
    }

    pub fn build(&self, config: SandboxConfig) -> Result<Arc<dyn SandboxBackend>> {
        let backend = self
            .factories
            .get(&config.backend)
            .with_context(|| format!("sandbox backend is not registered: {}", config.backend))?;
        let raw = config
            .backends
            .get(&config.backend)
            .map(|value| {
                value
                    .as_table()
                    .cloned()
                    .with_context(|| format!("sandbox.{} must be a table", config.backend))
            })
            .transpose()?
            .unwrap_or_default();
        backend(SandboxBackendConfig {
            raw,
            base_dir: config.base_dir,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SandboxRequest {
    pub command: String,
    pub timeout: Option<u64>,
    /// Host-provided variables exposed only to this sandbox command.
    #[serde(default)]
    pub envs: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SandboxOutput {
    pub status: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

/// A host-owned file to materialize in a sandbox workspace.
#[derive(Debug, Clone)]
pub struct SandboxFile {
    pub content: Vec<u8>,
    pub executable: bool,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn registry_passes_only_the_selected_backend_table_to_factories() {
        let captured = Arc::new(Mutex::new(None));
        let captured_by_factory = captured.clone();
        let mut registry = SandboxBackendRegistry::default();
        registry
            .register("custom", move |config| {
                *captured_by_factory.lock().unwrap() = Some(config.clone());
                Ok(Arc::new(
                    crate::sandbox::local::LocalSandboxBackend::from_config(config)?,
                ))
            })
            .unwrap();
        let config = SandboxConfig {
            backend: "custom".into(),
            backends: toml::toml! {
                custom = { enabled = false, workspace_root = "selected" }
                other = { marker = "not selected" }
            },
            base_dir: PathBuf::from("/config-base"),
        };

        registry.build(config).unwrap();

        let config = captured.lock().unwrap().clone().unwrap();
        assert_eq!(config.raw["workspace_root"].as_str(), Some("selected"));
        assert!(config.raw.get("other").is_none());
        assert_eq!(config.base_dir, PathBuf::from("/config-base"));
    }

    #[test]
    fn invocation_context_requires_a_stable_nonempty_identity() {
        assert!(SandboxInvocationContext::new(String::new(), None).is_err());
        let context = SandboxInvocationContext::new("Http:alice:chat".into(), None).unwrap();
        assert_eq!(context.session_id(), "Http:alice:chat");
    }
}
