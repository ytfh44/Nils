use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::empty_response::EmptyResponseOperation;
use oi_kit_agent::exit_on_error::ExitOnErrorOperation;
use oi_kit_agent::inference::{
    InferenceRequestPreparer, InferenceRunner, PreparedInferenceRequest,
};
use oi_kit_agent::machine::{MachineSession, StateMachine, Step};
use oi_kit_agent::max_turns::MaxTurnsOperation;
use oi_kit_agent::operation::{InferenceInput, Operation};
use oi_kit_agent::tool::ToolOperation;
use oi_kit_agent::tool_approval::ToolApprovalOperation;
use oi_kit_provider_types::base::Provider;
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::model::ModelConfig;
use tokio_util::sync::CancellationToken;

use crate::approval::NilsToolApproval;
use crate::config::ApprovalMode;
use crate::effect::NilsEffect;
use crate::prompt;
use crate::session::NilsSession;
use crate::tools::NilsToolProvider;

pub struct NilsPreparer;

#[async_trait]
impl InferenceRequestPreparer<NilsSession> for NilsPreparer {
    async fn prepare(
        &self,
        session: &NilsSession,
        _conversation: &Conversation,
        input: InferenceInput,
    ) -> Result<PreparedInferenceRequest> {
        Ok(PreparedInferenceRequest {
            system_prompt: prompt::system_prompt(session),
            tools: input.tools,
            additional_messages: Vec::new(),
        })
    }
}

pub fn build_machine(
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    mode: ApprovalMode,
    max_turns: u32,
    cancel: CancellationToken,
) -> StateMachine<'static, NilsSession, NilsEffect> {
    let approval: Arc<dyn oi_kit_agent::tool_approval::ToolApproval<NilsSession>> =
        Arc::new(NilsToolApproval::new(mode));
    let tools = ToolOperation::<NilsSession>::new().with_provider(Arc::new(NilsToolProvider));
    let inference = InferenceRunner::<NilsSession, NilsEffect>::new(provider, model_config)
        .with_request_preparer(Arc::new(NilsPreparer));
    let operations: Vec<Arc<dyn Operation<NilsSession, NilsEffect>>> = vec![
        Arc::new(ToolApprovalOperation::new(approval)),
        Arc::new(tools),
        Arc::new(MaxTurnsOperation::new(max_turns)),
        Arc::new(EmptyResponseOperation),
        Arc::new(ExitOnErrorOperation),
    ];
    let mut steps: Vec<Step<'static, NilsSession, NilsEffect>> =
        operations.into_iter().map(Step::Operation).collect();
    steps.push(Step::Inference(Arc::new(inference)));
    StateMachine::new(steps, cancel)
}

pub fn machine_session_count(session: &NilsSession) -> usize {
    session.conversation().map_or(0, Conversation::len)
}
