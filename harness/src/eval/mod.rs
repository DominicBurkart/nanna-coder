//! Evaluation reporting, analysis, and execution module.
//!
//! This module provides:
//! - **Report generation** for evaluation results ([`report`])
//! - **Eval runner** for executing single eval cases against the agent ([`runner`])
//!
//! The evaluation framework in [`crate::agent::eval`] provides the underlying
//! types, while [`runner`] bridges [`crate::agent::eval_case::EvalCase`] with
//! the [`crate::agent::AgentLoop`].

#[cfg(feature = "eval-runner")]
pub mod claude_cli;
pub mod report;
#[cfg(feature = "eval-runner")]
mod report_contract;
#[cfg(feature = "eval-runner")]
pub mod run_setup;
#[cfg(feature = "eval-runner")]
pub mod runner;
#[cfg(feature = "eval-runner")]
pub mod scoring;
#[cfg(all(unix, feature = "eval-runner"))]
pub mod supervisor;
pub mod swebench;
pub mod swebench_report;
pub mod swebench_results;
#[cfg(feature = "eval-runner")]
pub mod swebench_verify;

// Re-export commonly used types from the agent eval module
pub use crate::agent::eval::{
    AgentEvaluationResult, BatchEvaluationResult, EvaluationCategory, EvaluationMetrics,
};
pub use swebench::{adapt_to_eval_case, load_swebench_dataset, materialize, SWEBenchTask};
pub use swebench_report::SweBenchReport;
pub use swebench_results::{
    SweBenchInstanceResult, SweBenchRunConfig, SweBenchRunResult, TokenUsage as SweBenchTokenUsage,
};

// Re-export runner types (only available with the eval-runner feature)
#[cfg(feature = "eval-runner")]
pub use claude_cli::{ClaudeCodeError, ClaudeCodeRun, ClaudeCodeRunner};
#[cfg(feature = "eval-runner")]
pub use runner::{run_eval, AgentStop, EvalRunResult, EvalRunnerConfig, EvalRunnerError};
#[cfg(feature = "eval-runner")]
pub use scoring::{
    accept_exhausted, account_for_dataset, aggregate_scorecard, attempts_exhausted, AgentMetrics,
    AttemptBudget, InstanceAccount, InstanceState, InstanceStatus, Scorecard, ScorecardCategory,
    ScorecardMetadata, StateError, StoredVerdict, TerminalReason,
    INSTANCE_STATE_SCHEMA_VERSION as SCORING_INSTANCE_STATE_SCHEMA_VERSION,
    SCORECARD_SCHEMA_VERSION as SCORING_SCORECARD_SCHEMA_VERSION,
};
#[cfg(feature = "eval-runner")]
pub use swebench_verify::{InstanceVerdict, Prediction, VerifyConfig, VerifyError};
