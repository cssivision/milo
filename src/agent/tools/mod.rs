mod context;
mod current_time;
mod file_helpers;
mod mcp;
mod patch;
mod profile;
mod read_file;
mod search_files;
mod skills;
mod terminal;
mod todo;
mod write_file;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use rig::{agent::AgentBuilder, tool::Tool};

pub use context::ToolContext;
pub use current_time::CurrentTimeTool;
pub use mcp::McpToolset;
pub use patch::PatchTool;
pub use profile::ProfileTool;
pub use read_file::ReadFileTool;
pub use search_files::SearchFilesTool;
pub use skills::SkillsToolset;
pub use terminal::TerminalTool;
pub use todo::TodoListTool;
pub use write_file::WriteFileTool;

/// A request-scoped collection of runtime tools.
///
/// Toolsets receive host-provided dependencies through [`ToolContext`].
/// Built-in implementations register static tools; custom implementations may
/// asynchronously discover tools for the current request.
#[async_trait]
pub trait Toolset: Send + Sync {
    /// Stable configuration name used by `agent.disabled_toolsets`.
    fn name(&self) -> &str;

    async fn register(&self, builder: AgentBuilder, context: &ToolContext) -> Result<AgentBuilder>;
}

/// A toolset registration expanded for each request.
#[derive(Clone)]
pub struct ToolRegistration(Arc<dyn Toolset>);

impl ToolRegistration {
    /// Register one statically defined Rig tool through the Toolset pipeline.
    pub fn tool<T>(tool: T) -> Self
    where
        T: Tool + Clone + Send + Sync + 'static,
    {
        Self::toolset(SingleTool(tool))
    }

    pub fn toolset(toolset: impl Toolset + 'static) -> Self {
        Self(Arc::new(toolset))
    }

    pub async fn register(
        &self,
        builder: AgentBuilder,
        context: &ToolContext,
    ) -> Result<AgentBuilder> {
        self.0.register(builder, context).await
    }

    pub fn toolset_name(&self) -> Option<&str> {
        Some(self.0.name())
    }
}

struct SingleTool<T>(T);

#[async_trait]
impl<T> Toolset for SingleTool<T>
where
    T: Tool + Clone + Send + Sync + 'static,
{
    fn name(&self) -> &str {
        T::NAME
    }

    async fn register(
        &self,
        builder: AgentBuilder,
        _context: &ToolContext,
    ) -> Result<AgentBuilder> {
        Ok(builder.tool(self.0.clone()))
    }
}

/// The built-in toolset that updates a user's durable profile.
pub struct ProfileToolset;

#[async_trait]
impl Toolset for ProfileToolset {
    fn name(&self) -> &str {
        "profile"
    }

    async fn register(&self, builder: AgentBuilder, context: &ToolContext) -> Result<AgentBuilder> {
        Ok(builder.tool(profile::ProfileTool::new(
            context.profile_store(),
            context.clone(),
        )))
    }
}

/// The built-in toolset for sandbox workspace file operations.
pub struct FileToolset;

#[async_trait]
impl Toolset for FileToolset {
    fn name(&self) -> &str {
        "file"
    }

    async fn register(&self, builder: AgentBuilder, context: &ToolContext) -> Result<AgentBuilder> {
        Ok(builder
            .tool(read_file::ReadFileTool::new(context.clone()))
            .tool(write_file::WriteFileTool::new(context.clone()))
            .tool(patch::PatchTool::new(context.clone()))
            .tool(search_files::SearchFilesTool::new(context.clone())))
    }
}

/// The built-in toolset for foreground sandbox command execution.
pub struct TerminalToolset;

#[async_trait]
impl Toolset for TerminalToolset {
    fn name(&self) -> &str {
        "terminal"
    }

    async fn register(&self, builder: AgentBuilder, context: &ToolContext) -> Result<AgentBuilder> {
        Ok(builder.tool(terminal::TerminalTool::new(context.clone())))
    }
}

/// The built-in toolset for a session-local durable task checklist.
pub struct TodoToolset {
    root: std::path::PathBuf,
}

impl TodoToolset {
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait]
impl Toolset for TodoToolset {
    fn name(&self) -> &str {
        "todo"
    }

    async fn register(&self, builder: AgentBuilder, context: &ToolContext) -> Result<AgentBuilder> {
        Ok(builder.tool(todo::TodoListTool::new(
            self.root.clone(),
            context.session_key().to_string(),
            context.todo_scope(),
        )))
    }
}

/// The built-in toolset that reports the current time.
pub struct CurrentTimeToolset;

#[async_trait]
impl Toolset for CurrentTimeToolset {
    fn name(&self) -> &str {
        "current_time"
    }

    async fn register(
        &self,
        builder: AgentBuilder,
        _context: &ToolContext,
    ) -> Result<AgentBuilder> {
        Ok(builder.tool(current_time::CurrentTimeTool))
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use rig::agent::AgentBuilder;

    use super::{ToolRegistration, Toolset};

    struct RequestScopedToolset;

    #[async_trait::async_trait]
    impl Toolset for RequestScopedToolset {
        fn name(&self) -> &str {
            "request_scoped"
        }

        async fn register(
            &self,
            builder: AgentBuilder,
            _context: &super::ToolContext,
        ) -> Result<AgentBuilder> {
            Ok(builder)
        }
    }

    #[test]
    fn registers_a_runtime_toolset() {
        let registration = ToolRegistration::toolset(RequestScopedToolset);
        assert_eq!(registration.toolset_name(), Some("request_scoped"));
    }

    #[test]
    fn wraps_a_static_tool_as_a_toolset() {
        let registration = ToolRegistration::tool(super::CurrentTimeTool);
        assert_eq!(registration.toolset_name(), Some("current_time"));
    }
}
