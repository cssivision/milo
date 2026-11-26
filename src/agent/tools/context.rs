use std::sync::Arc;

use anyhow::Result;

use crate::sandbox::{SandboxBackend, SandboxInvocationContext};

/// Host-provided data shared by every tool in one agent conversation.
///
/// Like Hermes' tool context, this is the dependency-injection boundary for
/// tools. It intentionally contains only the sandbox capability for now;
/// future shared tool dependencies belong here rather than in concrete tools.
#[derive(Clone)]
pub struct ToolContext {
    sandbox: Arc<dyn SandboxBackend>,
    session_id: Arc<str>,
}

impl ToolContext {
    pub fn new(sandbox: Arc<dyn SandboxBackend>, session_id: impl Into<Arc<str>>) -> Result<Self> {
        let session_id = session_id.into();
        SandboxInvocationContext::new(session_id.clone())?;
        Ok(Self {
            sandbox,
            session_id,
        })
    }

    pub fn sandbox(&self) -> Arc<dyn SandboxBackend> {
        self.sandbox.clone()
    }

    /// Construct a fresh backend invocation context for one tool call while
    /// retaining the stable identity of its conversation.
    pub fn new_sandbox_invocation(&self) -> SandboxInvocationContext {
        SandboxInvocationContext::new(self.session_id.clone())
            .expect("ToolContext validates its session identity at construction")
    }
}
