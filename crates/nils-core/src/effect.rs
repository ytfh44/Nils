use oi_kit_agent::inference::InferenceEffect;
use oi_kit_agent::operation::{ConversationEffect, MachineEffect};
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::Message;
use oi_kit_provider_types::conversation::token_usage::ProviderUsage;

pub enum NilsEffect {
    Conversation(ConversationEffect),
    Usage(Box<ProviderUsage>),
}

impl From<Message> for NilsEffect {
    fn from(message: Message) -> Self {
        Self::Conversation(ConversationEffect::AppendMessage(message))
    }
}

impl From<Conversation> for NilsEffect {
    fn from(conversation: Conversation) -> Self {
        Self::Conversation(ConversationEffect::ReplaceConversation(conversation))
    }
}

impl From<ConversationEffect> for NilsEffect {
    fn from(effect: ConversationEffect) -> Self {
        Self::Conversation(effect)
    }
}

impl MachineEffect for NilsEffect {
    fn ensure_message_ids(&mut self) {
        if let Self::Conversation(effect) = self {
            effect.ensure_message_ids();
        }
    }
}

impl oi_kit_agent::compaction::CompactionEffect for NilsEffect {
    fn compact(conversation: Conversation) -> Self {
        Self::Conversation(ConversationEffect::ReplaceConversation(conversation))
    }
}

impl InferenceEffect for NilsEffect {
    fn record_usage(usage: ProviderUsage) -> Self {
        Self::Usage(Box::new(usage))
    }
}
