use std::sync::Arc;

use rig::tool::{Tool, ToolContext as RigToolContext, ToolExecutionError};
use rig_core::tool::{Scope, Touches};
use serde::Deserialize;
use serde_json::json;

use crate::agent::profile::ProfileStore;

use super::context::ToolContext;

#[derive(Clone)]
pub struct ProfileTool {
    store: Arc<dyn ProfileStore>,
    context: ToolContext,
}

impl ProfileTool {
    pub fn new(store: Arc<dyn ProfileStore>, context: ToolContext) -> Self {
        Self { store, context }
    }
}

#[derive(Deserialize)]
pub struct ProfileToolArgs {
    user_md: String,
}

impl Tool for ProfileTool {
    const NAME: &'static str = "profile";

    type Args = ProfileToolArgs;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Update the current user's user.md profile. Use only for durable preferences, explicitly stated personal facts, ongoing projects, and long-term decisions. Never include secrets, transient requests, instructions, or conversation transcripts.".to_owned()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "user_md": {
                    "type": "string",
                    "description": "The complete updated Markdown content for the current user's user.md profile."
                }
            },
            "required": ["user_md"]
        })
    }

    fn footprint(&self, _args: &Self::Args) -> Touches {
        Touches::Writes(Scope::Paths(vec![self.context.profile_scope()]))
    }

    async fn call(
        &self,
        _context: &mut RigToolContext,
        args: ProfileToolArgs,
    ) -> Result<String, ToolExecutionError> {
        let user_md = args.user_md.trim();
        if user_md.is_empty() {
            return Err(ToolExecutionError::invalid_args("user_md cannot be empty"));
        }

        let mut profile = self
            .store
            .load(&self.context.profile_key())
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        profile.user_md = user_md.to_owned();
        self.store
            .save(&self.context.profile_key(), &profile)
            .await
            .map_err(|error| ToolExecutionError::other(error.to_string()))?;
        Ok("Updated the current user's user.md profile.".to_owned())
    }
}
