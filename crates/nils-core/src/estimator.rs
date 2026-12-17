use async_trait::async_trait;
use oi_kit_context_management::TokenEstimator;
use oi_kit_provider_types::conversation::message::Message;

pub struct CharEstimator;

fn estimate_text(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

#[async_trait]
impl TokenEstimator for CharEstimator {
    async fn count_chat_tokens(&self, system: &str, messages: &[Message]) -> usize {
        let message_tokens: usize = messages
            .iter()
            .filter(|message| message.is_agent_visible())
            .map(|message| estimate_text(&message.agent_visible_content().as_concat_text()) + 4)
            .sum();
        estimate_text(system) + message_tokens + 3
    }

    async fn count_text_tokens(&self, text: &str) -> usize {
        estimate_text(text)
    }
}
