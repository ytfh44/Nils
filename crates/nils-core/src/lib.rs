//! Nils core: sessions, the oi-kit machine, providers, approvals, and JSONL storage.

pub mod agent;
pub mod approval;
pub mod broker;
pub mod cli_registry;
pub mod config;
pub mod effect;
pub mod estimator;
pub mod exec;
pub mod jobs;
pub mod machine;
pub mod namespace;
pub mod prompt;
pub mod provider;
pub mod selector;
pub mod session;
pub mod store;
pub mod tools;

pub use agent::{NilsAgent, TurnResult};
pub use broker::{
    ApprovalRequest, BUILTIN_TOOLS, BrokerApproval, BrokerOutcome, BrokerRequest, NilsBroker,
    NoApprovalChannel,
};
pub use cli_registry::{CliSubcommand, CliToolEntry, CliToolRegistry, TierString};
pub use config::{
    ApprovalAction, ApprovalConfig, ApprovalDecision, ApprovalMatrix, ApprovalMode, ApprovalTier,
    ApprovalTiers, NilsConfig,
};
pub use exec::{BrokerExecLauncher, ExecPolicy, SessionSandboxCtx, exec_policy, init_exec_policy};
pub use jobs::{Job, JobError, JobId, JobRegistry, JobStatus, RingBuffer};
pub use selector::{Selector, SelectorError, parse_selector};
pub use session::NilsSession;
pub use store::{NilsStore, SessionInfo};
pub use tools::session_sandbox_policy;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
