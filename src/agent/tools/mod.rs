mod context;
mod current_time;
mod file_helpers;
mod patch;
mod profile;
mod read_file;
mod search_files;
mod terminal;
mod todo;
mod write_file;

use std::sync::Arc;

use rig::{
    agent::AgentBuilder,
    message::ToolName,
    tool::{DynamicTool, IntoToolOutput, Tool, ToolExecutionError},
};

pub use context::ToolContext;
pub use current_time::CurrentTimeTool;
pub use patch::PatchTool;
pub use profile::ProfileTool;
pub use read_file::ReadFileTool;
pub use search_files::SearchFilesTool;
pub use terminal::TerminalTool;
pub use todo::TodoListTool;
pub use write_file::WriteFileTool;

/// A request-scoped collection of runtime tools.
///
/// Toolsets receive host-provided dependencies through [`ToolContext`], so a
/// custom implementation can choose its tools per conversation.
pub trait Toolset: Send + Sync {
    fn register(&self, builder: AgentBuilder, context: &ToolContext) -> AgentBuilder;
}

/// A registration accepted by an agent: either one direct tool or a toolset
/// expanded for each request.
#[derive(Clone)]
pub enum ToolRegistration {
    Tool(DynamicTool),
    Toolset(Arc<dyn Toolset>),
}

impl ToolRegistration {
    pub fn tool(tool: DynamicTool) -> Self {
        Self::Tool(tool)
    }

    pub fn toolset(toolset: impl Toolset + 'static) -> Self {
        Self::Toolset(Arc::new(toolset))
    }

    pub fn register(&self, builder: AgentBuilder, context: &ToolContext) -> AgentBuilder {
        match self {
            Self::Tool(tool) => builder.dynamic_tool(tool.clone()),
            Self::Toolset(toolset) => toolset.register(builder, context),
        }
    }
}

/// Adapt a typed Rig tool into a runtime-defined tool for direct registration
/// or use from a [`Toolset`].
pub fn dynamic_tool<T>(tool: T) -> DynamicTool
where
    T: Tool + 'static,
{
    let name = ToolName::new(T::NAME).expect("Tool::NAME must be a valid tool name");
    let description = tool.description();
    let parameters = tool.parameters();
    let annotations = tool.annotations();
    let tool = Arc::new(tool);

    DynamicTool::new_with_context(name, description, parameters, move |context, arguments| {
        let tool = tool.clone();
        Box::pin(async move {
            let arguments = serde_json::from_value(arguments).map_err(|error| {
                ToolExecutionError::invalid_args(format!("failed to parse tool arguments: {error}"))
            })?;
            let output = tool
                .call(context, arguments)
                .await
                .map_err(|error| tool.map_error(error))?;
            output.into_tool_output()
        })
    })
    .with_annotations(annotations)
}

/// The built-in toolset that updates a user's durable profile.
pub struct ProfileToolset;

impl Toolset for ProfileToolset {
    fn register(&self, builder: AgentBuilder, context: &ToolContext) -> AgentBuilder {
        builder.tool(profile::ProfileTool::new(
            context.profile_store(),
            context.clone(),
        ))
    }
}

/// The built-in toolset for sandbox workspace file operations.
pub struct FileToolset;

impl Toolset for FileToolset {
    fn register(&self, builder: AgentBuilder, context: &ToolContext) -> AgentBuilder {
        builder
            .tool(read_file::ReadFileTool::new(context.clone()))
            .tool(write_file::WriteFileTool::new(context.clone()))
            .tool(patch::PatchTool::new(context.clone()))
            .tool(search_files::SearchFilesTool::new(context.clone()))
    }
}

/// The built-in toolset for foreground sandbox command execution.
pub struct TerminalToolset;

impl Toolset for TerminalToolset {
    fn register(&self, builder: AgentBuilder, context: &ToolContext) -> AgentBuilder {
        builder.tool(terminal::TerminalTool::new(context.clone()))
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

impl Toolset for TodoToolset {
    fn register(&self, builder: AgentBuilder, context: &ToolContext) -> AgentBuilder {
        builder.tool(todo::TodoListTool::new(
            self.root.clone(),
            context.session_key().to_string(),
            context.todo_scope(),
        ))
    }
}

/// The built-in toolset that reports the current time.
pub struct CurrentTimeToolset;

impl Toolset for CurrentTimeToolset {
    fn register(&self, builder: AgentBuilder, _context: &ToolContext) -> AgentBuilder {
        builder.tool(current_time::CurrentTimeTool)
    }
}

#[cfg(test)]
mod tests {
    use rig::tool::{Tool, ToolContext, ToolExecutionError};
    use serde::Deserialize;
    use serde_json::json;

    use super::dynamic_tool;

    struct EchoTool;

    #[derive(Deserialize)]
    struct EchoArgs {
        value: String,
    }

    impl Tool for EchoTool {
        const NAME: &'static str = "echo";

        type Args = EchoArgs;
        type Output = String;
        type Error = ToolExecutionError;

        fn description(&self) -> String {
            "Return the supplied value.".into()
        }

        fn parameters(&self) -> serde_json::Value {
            json!({
                "type": "object",
                "properties": { "value": { "type": "string" } },
                "required": ["value"]
            })
        }

        async fn call(
            &self,
            _context: &mut ToolContext,
            args: Self::Args,
        ) -> Result<Self::Output, Self::Error> {
            Ok(args.value)
        }
    }

    #[tokio::test]
    async fn typed_tool_adapter_preserves_definition_and_execution() {
        let tool = dynamic_tool(EchoTool);

        assert_eq!(tool.name(), "echo");
        assert_eq!(tool.definition().parameters["required"], json!(["value"]));
        assert_eq!(
            tool.run(json!({ "value": "hello" }))
                .await
                .unwrap()
                .as_text(),
            Some("hello")
        );
    }
}
