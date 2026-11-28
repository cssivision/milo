use std::{collections::HashSet, path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use base64::Engine;
use futures_util::StreamExt;
use log::{info, warn};
use rig::{
    agent::{AgentBuilder, MultiTurnStreamItem},
    catalog::ModelSpec,
    completion::{Effort, GenerationOptions, Reasoning},
    message::{
        Audio, AudioMediaType, DocumentContent, DocumentData, DocumentMediaType,
        DocumentSourceKind, Image, ImageMediaType, MimeType, UserContent, Video, VideoMediaType,
    },
    providers::openai::{OpenAI, OpenAIConfig},
    streaming::{Item, StreamEvent},
};
use rig_memory::{
    DirStore, SummaryState, apply_summary, estimate_tokens, load, prepare_compaction, save,
    summary_request, summary_text, turn_prefix_request,
};

use crate::{
    agent::{
        profile::{Profile, ProfileStore},
        prompt::SYSTEM_PROMPT,
        skill::{FileSkillStore, SkillStore, sync_shared_skills},
        tools::{
            CurrentTimeToolset, FileToolset, McpToolset, ProfileToolset, SkillsToolset,
            TerminalToolset, TodoToolset, ToolContext, ToolRegistration,
        },
    },
    config::{AgentConfig, McpConfig, ModelConfig, ReasoningEffort, SandboxConfig},
    gateway::{
        Agent, AgentEvent, AgentStream, Channel, CompletionCallEvent, InboundMessage,
        ToolCallEvent, ToolResultEvent,
    },
    sandbox::{SandboxBackend, SandboxBackendRegistry, SandboxEnvProvider},
};

pub struct RigAgent<S: ProfileStore> {
    client: OpenAI,
    model_name: String,
    reasoning_effort: ReasoningEffort,
    system_prompt: Arc<str>,
    agent_config: AgentConfig,
    sandbox: Arc<dyn SandboxBackend>,
    skill_store: Arc<dyn SkillStore>,
    sandbox_env_provider: Option<Arc<dyn SandboxEnvProvider>>,
    profile_store: Arc<S>,
    tool_registrations: Arc<[ToolRegistration]>,
    conversation_store: DirStore,
    compaction: Option<CompactionPolicy>,
}

/// Configuration owned by the Rig-backed agent runtime.
pub struct RigAgentConfig {
    pub model: ModelConfig,
    pub agent: AgentConfig,
    pub sandbox: SandboxConfig,
    pub mcp: Vec<McpConfig>,
    pub storage_dir: PathBuf,
}

#[derive(Clone, Copy)]
struct CompactionPolicy {
    context_length: u64,
    trigger_tokens: u64,
    keep_recent_tokens: u64,
    max_attempts: usize,
}

impl CompactionPolicy {
    fn from_config(model: &ModelConfig, settings: &AgentConfig) -> Option<Self> {
        let context_length = u64::try_from(model.context_length?).ok()?;
        let trigger_tokens =
            ((context_length as f64) * settings.compression_threshold_percent()) as u64;

        Some(Self {
            context_length,
            trigger_tokens: trigger_tokens.max(1),
            // Retaining half of the trigger budget leaves room for the generated summary and
            // prevents an immediate follow-up compaction for the usual 50% threshold.
            keep_recent_tokens: (trigger_tokens / 2).max(1),
            max_attempts: settings.max_compression_attempts,
        })
    }
}

impl<S: ProfileStore> Clone for RigAgent<S> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            model_name: self.model_name.clone(),
            reasoning_effort: self.reasoning_effort,
            system_prompt: self.system_prompt.clone(),
            agent_config: self.agent_config.clone(),
            sandbox: self.sandbox.clone(),
            skill_store: self.skill_store.clone(),
            sandbox_env_provider: self.sandbox_env_provider.clone(),
            profile_store: self.profile_store.clone(),
            tool_registrations: self.tool_registrations.clone(),
            conversation_store: self.conversation_store.clone(),
            compaction: self.compaction,
        }
    }
}

fn session_key(channel: Channel, sender_id: &str, session_id: &str) -> String {
    format!("{channel:?}:{sender_id}:{session_id}")
}

fn profile_key(channel: Channel, sender_id: &str) -> String {
    format!("{channel:?}:{sender_id}")
}

fn tool_call_event(tool_call: rig::message::ToolCall) -> ToolCallEvent {
    ToolCallEvent {
        part: None,
        id: Some(tool_call.id.to_string()),
        name: Some(tool_call.function.name.to_string()),
        arguments: serde_json::Value::Object(tool_call.function.arguments),
        completed: true,
    }
}

fn tool_result_event(
    tool_result: rig::message::ToolResult,
    index: Option<usize>,
    count: Option<usize>,
    completed: bool,
) -> Result<ToolResultEvent> {
    let content = tool_result
        .content
        .iter()
        .map(serde_json::to_value)
        .collect::<serde_json::Result<_>>()?;

    Ok(ToolResultEvent {
        call_id: tool_result.call.to_string(),
        name: tool_result.name.to_string(),
        content,
        is_error: tool_result.is_error,
        index,
        count,
        completed,
    })
}

fn reasoning(effort: ReasoningEffort) -> Reasoning {
    match effort {
        ReasoningEffort::Off => Reasoning::Off,
        ReasoningEffort::Minimal => Reasoning::Effort(Effort::Minimal),
        ReasoningEffort::Low => Reasoning::Effort(Effort::Low),
        ReasoningEffort::Medium => Reasoning::Effort(Effort::Medium),
        ReasoningEffort::High => Reasoning::Effort(Effort::High),
        ReasoningEffort::XHigh => Reasoning::Effort(Effort::XHigh),
        ReasoningEffort::Max => Reasoning::Effort(Effort::Max),
    }
}

impl<S: ProfileStore + 'static> RigAgent<S> {
    pub async fn new(config: RigAgentConfig, profile_store: S) -> Result<Self> {
        let registry = SandboxBackendRegistry::with_local();
        let RigAgentConfig {
            model,
            agent: agent_config,
            sandbox,
            mcp,
            storage_dir,
        } = config;
        let system_prompt = match agent_config.system_prompt_file.as_deref() {
            Some(path) => std::fs::read_to_string(path)
                .with_context(|| format!("read agent.system_prompt_file {}", path.display()))?,
            None => SYSTEM_PROMPT.to_owned(),
        };
        let skills_root = storage_dir.join("skills");
        let shared_skills_root = skills_root.join("global");
        let profile_skills_root = skills_root.join("profiles");
        if let Some(source) = agent_config.shared_skills_dir.as_deref() {
            sync_shared_skills(source, &shared_skills_root)?;
        }
        let skill_store: Arc<dyn SkillStore> =
            Arc::new(FileSkillStore::new(shared_skills_root, profile_skills_root));
        let conversation_store = DirStore::open(storage_dir.join("sessions"))?;
        let compaction = CompactionPolicy::from_config(&model, &agent_config);
        if compaction.is_none() {
            warn!("context compression is disabled because no model context length is configured");
        }
        let mut tool_registrations = vec![
            ToolRegistration::toolset(CurrentTimeToolset),
            ToolRegistration::toolset(ProfileToolset),
            ToolRegistration::toolset(FileToolset),
            ToolRegistration::toolset(TerminalToolset),
            ToolRegistration::toolset(TodoToolset::new(storage_dir.join("todos"))),
            ToolRegistration::toolset(SkillsToolset),
        ];
        for config in mcp {
            let name = config.name.clone();
            let toolset = McpToolset::connect(&config).await?;
            info!(
                "connected MCP server {name}: discovered {} tool(s)",
                toolset.tool_count()
            );
            tool_registrations.push(ToolRegistration::toolset(toolset));
        }
        Ok(Self {
            client: OpenAIConfig::new(&model.api_key)
                .with_base_url(&model.base_url)
                .client(),
            model_name: model.model,
            reasoning_effort: if model.enable_reasoning {
                model.reasoning_effort
            } else {
                ReasoningEffort::Off
            },
            system_prompt: system_prompt.into(),
            agent_config,
            sandbox: registry.build(sandbox)?,
            skill_store,
            sandbox_env_provider: None,
            profile_store: Arc::new(profile_store),
            tool_registrations: tool_registrations.into(),
            conversation_store,
            compaction,
        })
    }

    /// Replace the default tool registrations.
    ///
    /// A registration can be an individual runtime tool or a request-scoped
    /// toolset. Toolsets are expanded when a message is processed.
    pub fn with_tool_registrations(
        mut self,
        registrations: impl IntoIterator<Item = ToolRegistration>,
    ) -> Self {
        self.tool_registrations = registrations.into_iter().collect();
        self
    }

    /// Add one direct tool or toolset while retaining existing registrations.
    pub fn with_tool_registration(mut self, registration: ToolRegistration) -> Self {
        let mut registrations = self.tool_registrations.as_ref().to_vec();
        registrations.push(registration);
        self.tool_registrations = registrations.into();
        self
    }

    /// Resolve host-provided environment variables for every sandbox command.
    pub fn with_sandbox_env_provider(
        mut self,
        provider: impl SandboxEnvProvider + 'static,
    ) -> Self {
        self.sandbox_env_provider = Some(Arc::new(provider));
        self
    }

    fn system_prompt(&self, profile: &Profile) -> String {
        let mut prompt = self.system_prompt.to_string();
        if !profile.soul_md.is_empty() {
            prompt.push_str("\n\nSoul:\n");
            prompt.push_str(&profile.soul_md);
        }
        if !profile.user_md.is_empty() {
            prompt.push_str("\n\nUser profile:\n");
            prompt.push_str(&profile.user_md);
        }
        prompt
    }

    async fn system_prompt_for(&self, profile_key: &str) -> Result<String> {
        let profile = self.profile_store.load(profile_key).await?;
        Ok(self.system_prompt(&profile))
    }
}

fn user_content(message: &InboundMessage) -> Result<Vec<UserContent>> {
    let mut content = vec![UserContent::text(message.text.clone())];

    for attachment in &message.attachments {
        let content_type = attachment
            .content_type
            .as_deref()
            .context("attachment has no content_type")?;
        let data = attachment
            .data
            .as_ref()
            .context("attachment has no resolved data")?;
        let source =
            DocumentSourceKind::Base64(base64::engine::general_purpose::STANDARD.encode(data));

        if let Some(media_type) = ImageMediaType::from_mime_type(content_type) {
            content.push(UserContent::Image(Image {
                data: source,
                media_type: Some(media_type),
                ..Image::default()
            }));
        } else if let Some(media_type) = AudioMediaType::from_mime_type(content_type) {
            content.push(UserContent::Audio(Audio {
                data: source,
                media_type: Some(media_type),
            }));
        } else if let Some(media_type) = VideoMediaType::from_mime_type(content_type) {
            content.push(UserContent::Video(Video {
                data: source,
                media_type: Some(media_type),
                additional_params: None,
            }));
        } else if let Some(media_type) = DocumentMediaType::from_mime_type(content_type) {
            let data = match media_type {
                DocumentMediaType::TXT
                | DocumentMediaType::RTF
                | DocumentMediaType::HTML
                | DocumentMediaType::CSS
                | DocumentMediaType::MARKDOWN
                | DocumentMediaType::CSV
                | DocumentMediaType::XML
                | DocumentMediaType::Javascript
                | DocumentMediaType::Python => DocumentData::Text(
                    String::from_utf8(data.clone())
                        .context("text attachment is not valid UTF-8")?,
                ),
                DocumentMediaType::PDF => DocumentData::File(source),
            };
            content.push(UserContent::Document(DocumentContent {
                data,
                media_type: Some(media_type),
                additional_params: None,
            }));
        } else {
            anyhow::bail!("unsupported attachment content_type {content_type:?}");
        }
    }

    Ok(content)
}

impl<S: ProfileStore + 'static> Agent for RigAgent<S> {
    fn respond_stream(&self, message: InboundMessage) -> AgentStream {
        let agent = self.clone();
        Box::pin(async_stream::try_stream! {
            let sender_id = message
                .source
                .sender_id
                .as_deref()
                .context("inbound message has no sender_id")?;
            let _metadata = (message.channel_type, sender_id, &message.platform_message_id);
            let session_key =
                session_key(message.channel_type, sender_id, &message.source.chat_id);
            let profile_key = profile_key(message.channel_type, sender_id);
            let system_prompt = agent.system_prompt_for(&profile_key).await?;
            let context = user_content(&message)?;
            let tool_context = ToolContext::new(
                agent.sandbox.clone(),
                session_key.clone(),
                agent.profile_store.clone(),
                profile_key,
                agent.skill_store.clone(),
                agent.sandbox_env_provider.clone(),
            )?;
            let disabled_toolsets = agent
                .agent_config
                .disabled_toolsets
                .iter()
                .cloned()
                .collect::<HashSet<_>>();
            let builder = AgentBuilder::new(agent.client.chat(&agent.model_name))
                .name("milo")
                .preamble(system_prompt)
                .options(
                    GenerationOptions::default()
                        .reasoning(reasoning(agent.reasoning_effort))
                        .parallel_tool_calls(true),
                )
                .memory(agent.conversation_store.clone());
            let mut builder = builder;
            for registration in agent.tool_registrations.iter() {
                if registration
                    .toolset_name()
                    .is_some_and(|name| disabled_toolsets.contains(name))
                {
                    continue;
                }
                builder = registration
                    .register(builder, &tool_context)
                    .await?;
            }
            let rig_agent = builder
                .default_max_turns(agent.agent_config.max_turns)
                .build();
            let mut stream = rig_agent
                .prompt(context)
                .conversation(session_key.clone())
                .tool_concurrency(agent.agent_config.max_parallel_tool_calls)
                .ordered_by_footprint(true)
                .stream();
            let mut output = String::new();

            while let Some(item) = stream.next().await {
                match item? {
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text { text, .. })) => {
                        output.push_str(&text);
                        yield AgentEvent::TextDelta(text);
                    }
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Reasoning { text, .. })) => {
                        yield AgentEvent::ReasoningDelta(text);
                    }
                    MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Arguments { part, json })) => {
                        yield AgentEvent::ToolCall(ToolCallEvent {
                            part: Some(part.index()),
                            id: None,
                            name: None,
                            arguments: serde_json::Value::String(json),
                            completed: false,
                        });
                    }
                    MultiTurnStreamItem::ToolCall { tool_call } => {
                        yield AgentEvent::ToolCall(tool_call_event(tool_call));
                    }
                    MultiTurnStreamItem::ToolResultItem { tool_result, index, count } => {
                        yield AgentEvent::ToolResult(
                            tool_result_event(tool_result, Some(index), Some(count), false)?
                        );
                    }
                    MultiTurnStreamItem::ToolResult { tool_result } => {
                        yield AgentEvent::ToolResult(tool_result_event(tool_result, None, None, true)?);
                    }
                    MultiTurnStreamItem::CompletionCall(call) => {
                        yield AgentEvent::CompletionCall(CompletionCallEvent {
                            call_index: call.call_index,
                            usage: serde_json::to_value(call.usage)?,
                            finish_reason: call.finish_reason.map(serde_json::to_value).transpose()?,
                        });
                    }
                    MultiTurnStreamItem::ModelTurnRetried { turn } => {
                        output.clear();
                        yield AgentEvent::Retried { turn };
                    }
                    MultiTurnStreamItem::FinalResponse(response) => {
                        let output = response.output();
                        agent.compact_conversation_async(session_key);
                        yield AgentEvent::Completed(output);
                        return;
                    }
                    _ => {}
                }
            }
        })
    }
}

impl<S: ProfileStore + 'static> RigAgent<S> {
    fn compact_conversation_async(&self, session_key: String) {
        let Some(policy) = self.compaction else {
            return;
        };
        let client = self.client.clone();
        let model_name = self.model_name.clone();
        let store = self.conversation_store.clone();

        tokio::spawn(async move {
            if let Err(error) =
                compact_conversation(client, model_name, store, session_key, policy).await
            {
                warn!("context compression failed: {error:#}");
            }
        });
    }
}

async fn compact_conversation(
    client: OpenAI,
    model_name: String,
    store: DirStore,
    session_key: String,
    policy: CompactionPolicy,
) -> Result<()> {
    let provider = rig::providers::registry::ProviderId::catalog("openai")
        .context("Rig does not recognize the OpenAI provider")?;
    let context_window = u32::try_from(policy.context_length).unwrap_or(u32::MAX);
    let model_spec = ModelSpec::new(provider, &model_name).with_context_window(context_window);

    for attempt in 1..=policy.max_attempts {
        let store_for_load = store.clone();
        let key_for_load = session_key.clone();
        let mut conversation =
            tokio::task::spawn_blocking(move || load(&store_for_load, &key_for_load))
                .await
                .context("join conversation load task")??;
        let tokens = estimate_tokens(conversation.messages());
        if tokens < policy.trigger_tokens {
            return Ok(());
        }
        let Some(prepared) = prepare_compaction(&conversation, policy.keep_recent_tokens, false)
        else {
            return Ok(());
        };

        let model = client.chat(&model_name);
        let request = summary_request(
            &prepared.to_summarize,
            (prepared.previous.as_ref(), ""),
            &model_spec,
            None,
        )?;
        let response = model.call(request).await?;
        let mut summary = summary_text(&response, "conversation summary")?;

        if !prepared.turn_prefix.is_empty() {
            let request = turn_prefix_request(&prepared.turn_prefix, "", &model_spec, None)?;
            let response = model.call(request).await?;
            let prefix = summary_text(&response, "split-turn summary")?;
            summary = rig_memory::merge_split_turn(&summary, &prefix);
        }

        let state = SummaryState {
            summary,
            read_files: prepared.files.read_files,
            modified_files: prepared.files.modified_files,
        };
        if apply_summary(&mut conversation, &prepared.replaces, &state).is_none() {
            continue;
        }

        let store_for_save = store.clone();
        let key_for_save = session_key.clone();
        tokio::task::spawn_blocking(move || {
            save(&store_for_save, &key_for_save, &mut conversation)
        })
        .await
        .context("join conversation save task")??;
        info!(
            "compacted conversation {session_key} after {attempt} attempt(s), estimated tokens: {tokens}"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn session_key_is_user_scoped() {
        assert_ne!(
            session_key(Channel::Http, "alice", "shared"),
            session_key(Channel::Http, "bob", "shared")
        );
    }

    #[test]
    fn compaction_policy_uses_the_configured_context_length() {
        let model = ModelConfig {
            api_key: "key".into(),
            base_url: "https://example.com/v1".into(),
            model: "test".into(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Medium,
            context_length: Some(1_000),
        };
        let settings = AgentConfig::default();

        let policy = CompactionPolicy::from_config(&model, &settings).unwrap();

        assert_eq!(policy.context_length, 1_000);
        assert_eq!(policy.trigger_tokens, 750);
        assert_eq!(policy.keep_recent_tokens, 375);
        assert_eq!(policy.max_attempts, 3);
    }

    #[test]
    fn compaction_policy_is_disabled_without_a_context_length() {
        let model = ModelConfig {
            api_key: "key".into(),
            base_url: "https://example.com/v1".into(),
            model: "test".into(),
            enable_reasoning: false,
            reasoning_effort: ReasoningEffort::Medium,
            context_length: None,
        };

        assert!(CompactionPolicy::from_config(&model, &AgentConfig::default()).is_none());
    }

    #[test]
    fn converts_image_attachments_to_user_content() {
        let message = InboundMessage {
            channel_type: Channel::Http,
            platform_message_id: "message".into(),
            msg_type: crate::gateway::GatewayInboundMessageType::Text,
            text: "describe this".into(),
            attachments: vec![crate::gateway::GatewayAttachment {
                attachment_id: None,
                content_type: Some("image/png".into()),
                file_name: None,
                data: Some(vec![1, 2, 3]),
                uri: None,
                metadata: HashMap::new(),
            }],
            source: crate::gateway::GatewayMessageSource {
                chat_id: "session".into(),
                sender_id: Some("alice".into()),
                metadata: HashMap::new(),
            },
            metadata: HashMap::new(),
        };

        let content = user_content(&message).unwrap();

        assert!(matches!(content[0], UserContent::Text(_)));
        assert!(matches!(content[1], UserContent::Image(_)));
    }

    #[test]
    fn rejects_unknown_attachment_types() {
        let message = InboundMessage {
            channel_type: Channel::Http,
            platform_message_id: "message".into(),
            msg_type: crate::gateway::GatewayInboundMessageType::Text,
            text: "inspect this".into(),
            attachments: vec![crate::gateway::GatewayAttachment {
                attachment_id: None,
                content_type: Some("application/zip".into()),
                file_name: None,
                data: Some(vec![1, 2, 3]),
                uri: None,
                metadata: HashMap::new(),
            }],
            source: crate::gateway::GatewayMessageSource {
                chat_id: "session".into(),
                sender_id: Some("alice".into()),
                metadata: HashMap::new(),
            },
            metadata: HashMap::new(),
        };

        assert!(user_content(&message).is_err());
    }
}
