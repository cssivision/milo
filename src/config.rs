use std::{
    collections::{BTreeMap, HashSet},
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub gateway: Vec<GatewayConfig>,
    #[serde(default)]
    pub mcp: Vec<McpConfig>,
    pub model: ModelConfig,
    #[serde(default)]
    pub agent: AgentConfig,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default = "defaults::storage_dir")]
    pub storage_dir: PathBuf,
    #[serde(default = "defaults::profile_dir")]
    pub profile_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GatewayConfig {
    Wecom(WecomConfig),
    Http(HttpConfig),
}

#[derive(Debug, Clone, Deserialize)]
pub struct WecomConfig {
    pub bot_id: String,
    pub secret: String,
    #[serde(default = "defaults::websocket_url")]
    pub websocket_url: String,
    #[serde(default = "defaults::policy")]
    pub dm_policy: AccessPolicy,
    #[serde(default = "defaults::policy")]
    pub group_policy: AccessPolicy,
    #[serde(default)]
    pub dm_allow_from: Vec<String>,
    #[serde(default)]
    pub group_allow_from: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    /// Enables model reasoning. Disabled by default even when an effort is configured.
    #[serde(default)]
    pub enable_reasoning: bool,
    #[serde(default = "defaults::reasoning_effort")]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub context_length: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpConfig {
    #[serde(default = "defaults::http_listen_addr")]
    pub listen_addr: String,
    pub bearer_token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpConfig {
    /// A unique, model-visible namespace for tools supplied by this server.
    pub name: String,
    /// The Streamable HTTP MCP endpoint.
    pub url: String,
    /// Optional static HTTP headers sent with every MCP request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    /// Optional UTF-8 file whose contents replace the built-in system prompt.
    #[serde(default)]
    pub system_prompt_file: Option<PathBuf>,
    /// Optional directory whose SOUL.md and USER.md seed missing personal profile files.
    #[serde(default)]
    pub profile_path: Option<PathBuf>,
    /// Optional source directory copied to the local shared-skill mirror at startup.
    #[serde(default)]
    pub shared_skills_dir: Option<PathBuf>,
    /// Toolset names disabled for every agent request.
    #[serde(default)]
    pub disabled_toolsets: Vec<String>,
    #[serde(default)]
    pub compression_threshold_percent: Option<f64>,
    #[serde(default = "defaults::max_compression_attempts")]
    pub max_compression_attempts: usize,
    #[serde(default = "defaults::max_turns")]
    pub max_turns: usize,
    #[serde(default = "defaults::max_parallel_tool_calls")]
    pub max_parallel_tool_calls: usize,
    /// Total wall-clock timeout for one agent run.
    #[serde(default = "defaults::run_timeout_seconds")]
    pub run_timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    #[serde(default = "defaults::log_level")]
    pub level: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SandboxConfig {
    #[serde(default = "defaults::sandbox_backend")]
    pub backend: String,
    /// Backend-specific nested TOML tables, retained without interpretation by
    /// the generic configuration layer.
    #[serde(flatten)]
    pub backends: toml::Table,
    #[serde(skip, default = "defaults::config_base_dir")]
    pub(crate) base_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccessPolicy {
    Open,
    Allowlist,
    Disabled,
}

impl Config {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let content = fs::read_to_string(path)
            .with_context(|| format!("read configuration {}", path.display()))?;
        let mut config: Self = toml::from_str(&content)
            .with_context(|| format!("parse configuration {}", path.display()))?;
        if config.storage_dir.is_relative() {
            config.storage_dir = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&config.storage_dir);
        }
        if config.profile_dir.is_relative() {
            config.profile_dir = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&config.profile_dir);
        }
        if let Some(prompt_file) = &mut config.agent.system_prompt_file
            && prompt_file.is_relative()
        {
            *prompt_file = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&*prompt_file);
        }
        if let Some(profile_path) = &mut config.agent.profile_path
            && profile_path.is_relative()
        {
            *profile_path = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&*profile_path);
        }
        if let Some(skills_dir) = &mut config.agent.shared_skills_dir
            && skills_dir.is_relative()
        {
            *skills_dir = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&*skills_dir);
        }
        config.sandbox.base_dir = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        required("model.api_key", &self.model.api_key)?;
        required("model.base_url", &self.model.base_url)?;
        required("model.model", &self.model.model)?;
        if self.model.context_length == Some(0) {
            bail!("model.context_length must be greater than zero");
        }
        if self
            .agent
            .compression_threshold_percent
            .is_some_and(|threshold| !(0.0..=1.0).contains(&threshold) || threshold == 0.0)
        {
            bail!("agent.compression_threshold_percent must be greater than zero and at most one");
        }
        if self.agent.max_compression_attempts == 0 {
            bail!("agent.max_compression_attempts must be greater than zero");
        }
        if self.agent.max_turns == 0 {
            bail!("agent.max_turns must be greater than zero");
        }
        if self.agent.max_parallel_tool_calls == 0 {
            bail!("agent.max_parallel_tool_calls must be greater than zero");
        }
        if self.agent.run_timeout_seconds == 0 {
            bail!("agent.run_timeout_seconds must be greater than zero");
        }
        if let Some(name) = self
            .agent
            .disabled_toolsets
            .iter()
            .find(|name| name.trim().is_empty())
        {
            bail!("agent.disabled_toolsets cannot contain an empty toolset name: {name:?}");
        }
        if self.storage_dir.as_os_str().is_empty() {
            bail!("storage_dir cannot be empty");
        }
        if self.profile_dir.as_os_str().is_empty() {
            bail!("profile_dir cannot be empty");
        }
        required("sandbox.backend", &self.sandbox.backend)?;

        if self.gateway.is_empty() {
            bail!("at least one [[gateway]] entry is required");
        }

        let mut mcp_names = HashSet::new();
        for mcp in &self.mcp {
            validate_mcp(mcp)?;
            if !mcp_names.insert(&mcp.name) {
                bail!("duplicate MCP server name: {}", mcp.name);
            }
        }

        let mut http_listen_addrs = HashSet::new();
        for gateway in &self.gateway {
            match gateway {
                GatewayConfig::Wecom(config) => validate_wecom(config)?,
                GatewayConfig::Http(config) => {
                    required("gateway.bearer_token", &config.bearer_token)?;
                    let addr: SocketAddr = config
                        .listen_addr
                        .parse()
                        .with_context(|| "gateway.listen_addr must be an IP address and port")?;
                    if !http_listen_addrs.insert(addr) {
                        bail!("duplicate HTTP gateway listen_addr: {addr}");
                    }
                }
            }
        }
        Ok(())
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_prompt_file: None,
            profile_path: None,
            shared_skills_dir: None,
            disabled_toolsets: vec![],
            compression_threshold_percent: None,
            max_compression_attempts: defaults::max_compression_attempts(),
            max_turns: defaults::max_turns(),
            max_parallel_tool_calls: defaults::max_parallel_tool_calls(),
            run_timeout_seconds: defaults::run_timeout_seconds(),
        }
    }
}

impl AgentConfig {
    pub fn compression_threshold_percent(&self) -> f64 {
        self.compression_threshold_percent
            .unwrap_or_else(defaults::compression_threshold_percent)
    }

    pub fn is_toolset_disabled(&self, name: &str) -> bool {
        self.disabled_toolsets
            .iter()
            .any(|disabled| disabled == name)
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: defaults::log_level(),
        }
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            backend: defaults::sandbox_backend(),
            backends: toml::Table::new(),
            base_dir: defaults::config_base_dir(),
        }
    }
}

fn required(name: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{name} cannot be empty");
    }
    Ok(())
}

fn validate_allowlist(name: &str, policy: AccessPolicy, entries: &[String]) -> Result<()> {
    if policy == AccessPolicy::Allowlist && entries.is_empty() {
        bail!("{name} must not be empty when its policy is allowlist");
    }
    Ok(())
}

fn validate_wecom(config: &WecomConfig) -> Result<()> {
    required("gateway.bot_id", &config.bot_id)?;
    required("gateway.secret", &config.secret)?;
    if !(config.websocket_url.starts_with("wss://") || config.websocket_url.starts_with("ws://")) {
        bail!("gateway.websocket_url must start with ws:// or wss://");
    }
    validate_allowlist(
        "gateway.dm_allow_from",
        config.dm_policy,
        &config.dm_allow_from,
    )?;
    validate_allowlist(
        "gateway.group_allow_from",
        config.group_policy,
        &config.group_allow_from,
    )?;
    Ok(())
}

fn validate_mcp(config: &McpConfig) -> Result<()> {
    required("mcp.name", &config.name)?;
    required("mcp.url", &config.url)?;
    let url = reqwest::Url::parse(&config.url).context("mcp.url must be a valid URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("mcp.url must start with http:// or https://");
    }
    for (name, value) in &config.headers {
        http::HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("invalid MCP HTTP header name: {name}"))?;
        http::HeaderValue::from_str(value)
            .with_context(|| format!("invalid MCP HTTP header value for {name}"))?;
    }
    Ok(())
}

mod defaults {
    use super::{AccessPolicy, ReasoningEffort};
    use std::path::PathBuf;

    const WECOM_WS_URL: &str = "wss://openws.work.weixin.qq.com";
    const HTTP_LISTEN_ADDR: &str = "127.0.0.1:3000";
    const REASONING_EFFORT: ReasoningEffort = ReasoningEffort::Medium;
    const COMPRESSION_THRESHOLD_PERCENT: f64 = 0.75;
    const MAX_COMPRESSION_ATTEMPTS: usize = 3;
    const MAX_TURNS: usize = 99;
    const MAX_PARALLEL_TOOL_CALLS: usize = 16;
    const RUN_TIMEOUT_SECONDS: u64 = 300;
    const LOG_LEVEL: &str = "info";
    const STORAGE_DIR: &str = ".milo";
    const PROFILE_DIR: &str = ".milo/profile";
    const SANDBOX_BACKEND: &str = "local";

    pub(super) fn websocket_url() -> String {
        WECOM_WS_URL.to_owned()
    }

    pub(super) fn http_listen_addr() -> String {
        HTTP_LISTEN_ADDR.to_owned()
    }

    pub(super) fn policy() -> AccessPolicy {
        AccessPolicy::Open
    }

    pub(super) const fn reasoning_effort() -> ReasoningEffort {
        REASONING_EFFORT
    }

    pub(super) const fn compression_threshold_percent() -> f64 {
        COMPRESSION_THRESHOLD_PERCENT
    }

    pub(super) const fn max_compression_attempts() -> usize {
        MAX_COMPRESSION_ATTEMPTS
    }

    pub(super) const fn max_turns() -> usize {
        MAX_TURNS
    }

    pub(super) const fn max_parallel_tool_calls() -> usize {
        MAX_PARALLEL_TOOL_CALLS
    }

    pub(super) const fn run_timeout_seconds() -> u64 {
        RUN_TIMEOUT_SECONDS
    }

    pub(super) fn log_level() -> String {
        LOG_LEVEL.to_owned()
    }

    pub(super) fn storage_dir() -> PathBuf {
        PathBuf::from(STORAGE_DIR)
    }

    pub(super) fn profile_dir() -> PathBuf {
        PathBuf::from(PROFILE_DIR)
    }

    pub(super) fn sandbox_backend() -> String {
        SANDBOX_BACKEND.to_owned()
    }

    pub(super) fn config_base_dir() -> PathBuf {
        PathBuf::from(".")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_policy_requires_users() {
        let config = Config {
            gateway: vec![GatewayConfig::Wecom(WecomConfig {
                bot_id: "bot".into(),
                secret: "secret".into(),
                websocket_url: defaults::websocket_url(),
                dm_policy: AccessPolicy::Allowlist,
                group_policy: AccessPolicy::Open,
                dm_allow_from: vec![],
                group_allow_from: vec![],
            })],
            mcp: vec![],
            model: ModelConfig {
                api_key: "key".into(),
                base_url: "https://example.com/v1".into(),
                model: "model".into(),
                enable_reasoning: false,
                reasoning_effort: defaults::reasoning_effort(),
                context_length: None,
            },
            agent: AgentConfig::default(),
            log: LogConfig::default(),
            sandbox: SandboxConfig::default(),
            storage_dir: defaults::storage_dir(),
            profile_dir: defaults::profile_dir(),
        };

        assert!(config.validate().is_err());
    }

    #[test]
    fn parses_multiple_gateway_types() {
        let config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "wecom"
                bot_id = "bot"
                secret = "secret"

                [[gateway]]
                type = "http"
                listen_addr = "127.0.0.1:3000"
                bearer_token = "token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"
            "#,
        )
        .unwrap();

        config.validate().unwrap();
        assert!(matches!(&config.gateway[0], GatewayConfig::Wecom(_)));
        assert!(matches!(&config.gateway[1], GatewayConfig::Http(_)));
    }

    #[test]
    fn validates_run_timeout() {
        let config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"

                [agent]
                run_timeout_seconds = 30
            "#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.agent.run_timeout_seconds, 30);

        let invalid: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"

                [agent]
                run_timeout_seconds = 0
            "#,
        )
        .unwrap();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn parses_mcp_servers_with_static_headers() {
        let config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [[mcp]]
                name = "github"
                url = "https://mcp.example.com/mcp"

                [mcp.headers]
                Authorization = "Bearer token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"
            "#,
        )
        .unwrap();

        config.validate().unwrap();
        assert_eq!(config.mcp.len(), 1);
        assert_eq!(config.mcp[0].headers["Authorization"], "Bearer token");
    }

    #[test]
    fn rejects_duplicate_or_invalid_mcp_servers() {
        let mut config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [[mcp]]
                name = "remote"
                url = "https://one.example.com/mcp"

                [[mcp]]
                name = "remote"
                url = "ftp://two.example.com/mcp"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"
            "#,
        )
        .unwrap();

        assert!(config.validate().is_err());
        config.mcp[1].name = "other".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn parses_and_validates_disabled_toolsets() {
        let config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"

                [agent]
                disabled_toolsets = ["terminal", "mcp:github"]
            "#,
        )
        .unwrap();

        config.validate().unwrap();
        assert!(config.agent.is_toolset_disabled("terminal"));
        assert!(config.agent.is_toolset_disabled("mcp:github"));
        assert!(!config.agent.is_toolset_disabled("file"));
    }

    #[test]
    fn context_compression_is_optional_with_sensible_defaults() {
        let config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"
            "#,
        )
        .unwrap();

        config.validate().unwrap();
        assert_eq!(config.model.context_length, None);
        assert!(!config.model.enable_reasoning);
        assert_eq!(config.model.reasoning_effort, ReasoningEffort::Medium);
        assert_eq!(config.agent.compression_threshold_percent(), 0.75);
        assert_eq!(config.agent.max_compression_attempts, 3);
        assert!(config.agent.disabled_toolsets.is_empty());
    }

    #[test]
    fn parses_agent_file_paths() {
        let config: Config = toml::from_str(
            r#"
                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"

                [agent]
                system_prompt_file = "prompts/system.md"
                profile_path = "profiles/default"
                shared_skills_dir = "skills"
            "#,
        )
        .unwrap();

        assert_eq!(
            config.agent.system_prompt_file,
            Some(PathBuf::from("prompts/system.md"))
        );
        assert_eq!(
            config.agent.shared_skills_dir,
            Some(PathBuf::from("skills"))
        );
        assert_eq!(
            config.agent.profile_path,
            Some(PathBuf::from("profiles/default"))
        );
    }

    #[test]
    fn rejects_invalid_context_compression_settings() {
        let mut config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"
            "#,
        )
        .unwrap();

        config.model.context_length = Some(0);
        assert!(config.validate().is_err());

        config.model.context_length = Some(1);
        config.agent.compression_threshold_percent = Some(1.1);
        assert!(config.validate().is_err());

        config.agent.compression_threshold_percent = Some(0.5);
        config.agent.max_compression_attempts = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn preserves_nested_backend_configuration_without_interpreting_it() {
        let config: Config = toml::from_str(
            r#"
                [[gateway]]
                type = "http"
                bearer_token = "token"

                [model]
                api_key = "key"
                base_url = "https://example.com/v1"
                model = "test"

                [sandbox]
                backend = "local"

                [sandbox.local]
                enabled = true
                workspace_root = "workspace"
            "#,
        )
        .unwrap();

        assert_eq!(config.sandbox.backend, "local");
        assert_eq!(
            config.sandbox.backends["local"]["workspace_root"].as_str(),
            Some("workspace")
        );
    }
}
