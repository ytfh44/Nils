use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use oi_kit_provider_types::base::{MessageStream, Provider};
use oi_kit_provider_types::conversation::message::{Message, MessageContent};
use oi_kit_provider_types::conversation::token_usage::ProviderUsage;
use oi_kit_provider_types::errors::ProviderError;
use oi_kit_provider_types::model::ModelConfig;
use oi_kit_providers::anthropic::AnthropicProviderBuilder;
use oi_kit_providers::api_client::{ApiClient, AuthMethod};
use oi_kit_providers::openai::OpenAiProvider;
use rmcp::model::CallToolRequestParams;

use crate::config::NilsConfig;

pub struct MockProvider;

#[async_trait]
impl Provider for MockProvider {
    fn get_name(&self) -> &str {
        "mock"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        _system: &str,
        messages: &[Message],
        _tools: &[rmcp::model::Tool],
    ) -> Result<MessageStream, ProviderError> {
        if let Some(message) = messages.last() {
            let text = message.user_visible_content().as_concat_text();
            if let Some(path) = text.strip_prefix("read ") {
                let call = CallToolRequestParams::new("read").with_arguments(
                    serde_json::json!({ "path": path.trim() })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                let request = Message::assistant().with_tool_request("mock_read", Ok(call));
                return Ok(Box::pin(futures::stream::iter(vec![Ok((
                    Some(request),
                    None,
                ))])));
            }
            if let Some(path) = text.strip_prefix("write ") {
                let call = CallToolRequestParams::new("write").with_arguments(
                    serde_json::json!({ "path": path.trim(), "content": "hello from mock" })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                let request = Message::assistant().with_tool_request("mock_write", Ok(call));
                return Ok(Box::pin(futures::stream::iter(vec![Ok((
                    Some(request),
                    None,
                ))])));
            }
            if message
                .content
                .iter()
                .any(|content| matches!(content, MessageContent::ToolResponse(_)))
            {
                return Ok(Box::pin(futures::stream::iter(vec![Ok((
                    Some(Message::assistant().with_text("mock: tool completed")),
                    None,
                ))])));
            }
        }
        let last = messages
            .last()
            .map(|message| message.user_visible_content().as_concat_text())
            .unwrap_or_default();
        let text = format!("mock reply to: {last}");
        Ok(Box::pin(futures::stream::iter(vec![Ok((
            Some(Message::assistant().with_text(text)),
            None,
        ))])))
    }
}

pub fn build_provider(
    config: &NilsConfig,
    name: &str,
    model: &str,
    base_url: Option<&str>,
) -> Result<(Arc<dyn Provider>, ModelConfig)> {
    let model_config = ModelConfig::new(model);
    if name == "mock" {
        return Ok((Arc::new(MockProvider), model_config));
    }
    let provider_config = config.provider_config(name);
    let key_env = provider_config
        .api_key_env
        .as_deref()
        .unwrap_or(match name {
            "openai" => "OPENAI_API_KEY",
            "anthropic" => "ANTHROPIC_API_KEY",
            _ => anyhow::bail!("provider {name} has no api_key_env"),
        });
    let api_key =
        std::env::var(key_env).with_context(|| format!("missing {key_env} for provider {name}"))?;
    let host = base_url
        .or(provider_config.base_url.as_deref())
        .unwrap_or(match name {
            "openai" => "https://api.openai.com",
            "anthropic" => "https://api.anthropic.com",
            _ => anyhow::bail!("provider {name} has no base_url"),
        })
        .to_string();
    match name {
        "openai" => {
            let client = ApiClient::new_with_tls(host, AuthMethod::BearerToken(api_key), None)?;
            Ok((Arc::new(OpenAiProvider::new(client)), model_config))
        }
        "anthropic" => {
            let client = ApiClient::new_with_tls(
                host,
                AuthMethod::ApiKey {
                    header_name: "x-api-key".to_string(),
                    key: api_key,
                },
                None,
            )?;
            Ok((
                Arc::new(AnthropicProviderBuilder::new(client).build()),
                model_config,
            ))
        }
        other => anyhow::bail!("unsupported provider {other}"),
    }
}

pub fn provider_names() -> &'static [&'static str] {
    &["openai", "anthropic", "mock"]
}

#[allow(dead_code)]
pub fn usage_is_empty(usage: &ProviderUsage) -> bool {
    usage.usage.total_tokens.unwrap_or(0) == 0
}
