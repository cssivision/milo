use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rig::{
    message::ToolName,
    tool::{
        DynamicTool,
        rmcp::{McpConnection, client_config},
    },
};
use rmcp::{
    ServiceExt,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};

use crate::config::McpConfig;

use super::{ToolContext, Toolset};

/// Tools discovered from one remote Streamable HTTP MCP server.
///
/// The connection is retained for the lifetime of this toolset so all
/// registered MCP tools continue to have an active client session.
pub struct McpToolset {
    name: String,
    _connection: McpConnection,
    tools: Arc<[DynamicTool]>,
}

impl McpToolset {
    pub async fn connect(config: &McpConfig) -> Result<Self> {
        let headers = config
            .headers
            .iter()
            .map(|(name, value)| {
                Ok((
                    http::HeaderName::from_bytes(name.as_bytes())
                        .with_context(|| format!("invalid MCP HTTP header name: {name}"))?,
                    http::HeaderValue::from_str(value)
                        .with_context(|| format!("invalid MCP HTTP header value for {name}"))?,
                ))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(config.url.clone())
                .custom_headers(headers),
        );
        let connection = McpConnection::new(
            client_config("milo", env!("CARGO_PKG_VERSION"))
                .serve(transport)
                .await
                .with_context(|| format!("connect MCP server {}", config.name))?,
        );
        let tools = connection
            .tools()
            .await
            .with_context(|| format!("list tools from MCP server {}", config.name))?
            .into_iter()
            .map(|tool| {
                let original_name = tool.name();
                let name = model_tool_name(&config.name, original_name)?;
                DynamicTool::try_from(tool.with_name(name)).map_err(|error| anyhow::anyhow!(error))
            })
            .collect::<Result<Vec<_>>>()?;

        if tools.is_empty() {
            bail!("MCP server {} exposes no tools", config.name);
        }

        Ok(Self {
            name: format!("mcp:{}", config.name),
            _connection: connection,
            tools: tools.into(),
        })
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }
}

fn model_tool_name(server_name: &str, tool_name: &str) -> Result<ToolName> {
    ToolName::new(format!("{server_name}__{tool_name}")).map_err(|error| anyhow::anyhow!(error))
}

#[async_trait]
impl Toolset for McpToolset {
    fn name(&self) -> &str {
        &self.name
    }

    async fn register(
        &self,
        builder: rig::agent::AgentBuilder,
        _context: &ToolContext,
    ) -> Result<rig::agent::AgentBuilder> {
        Ok(self
            .tools
            .iter()
            .cloned()
            .fold(builder, |builder, tool| builder.dynamic_tool(tool)))
    }
}

#[cfg(test)]
mod tests {
    use super::model_tool_name;

    #[test]
    fn prefixes_tools_with_the_server_name() {
        assert_eq!(
            model_tool_name("github", "search_issues").unwrap(),
            "github__search_issues"
        );
    }
}
