//! Agent architecture implementation
//!
//! This module implements the main agent control loop following ARCHITECTURE.md:
//!
//! 1. Application State 1 → **Entity Enrichment**
//! 2. Entity Enrichment → **Plan Entity Modification** ← User Prompt
//! 3. Plan Entity Modification → **Perform Entity Modification**
//! 4. Perform Entity Modification → **Update Entities**
//! 5. Update Entities → **Task Complete?**
//! 6. If Yes → Application State 2 (completed)
//! 7. If No → **Entity Modification Decision**
//! 8. Decision → **Query Entities (RAG)** → back to Decision
//! 9. Decision → **Plan Entity Modification** (loop)

pub mod agents_md;
pub mod eval;
pub mod eval_case;
mod history_fit;
pub mod project_detect;
pub mod project_prompt;
pub mod prompts;
pub mod rag;
pub mod report;
mod tool_output;

pub use history_fit::{context_budget_chars_from, context_budget_chars_from_env};
pub use report::{AgentRunReport, TokenUsageDto, ToolCallSummary, SCHEMA_VERSION};

use crate::action_auditor::{ActionAuditLogEntry, ActionDenied};
use crate::effects::EffectRecord;
use crate::entities::context::types::{ContextEntity, ToolCallRecord};
use crate::entities::{EntityStore, InMemoryEntityStore};
use crate::scope::ScopeDenial;
use crate::tools::{ToolError, ToolRegistry};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use thiserror::Error;

use model::provider::ModelProvider;
use model::types::{
    ChatMessage, ChatRequest, ChatResponse, FinishReason, MessageRole, ToolCall, ToolDefinition,
    Usage,
};

const MAX_LLM_RESPONSE_LENGTH: usize = 2000;
const DEFAULT_PLANNING_RAG_LIMIT: usize = 10;
const DEFAULT_QUERY_RAG_LIMIT: usize = 5;
const PLANNING_TEMPERATURE: f32 = 0.7;
const COMPLETION_TEMPERATURE: f32 = 0.2;
const DECISION_TEMPERATURE: f32 = 0.3;
const DEFAULT_MODEL: &str = "qwen2.5:0.5b";
const MAX_TURNS_WITHOUT_EDIT: usize = 32;
const FILE_EDIT_TOOLS: &[&str] = &["edit_file", "insert_line", "write_file"];
const DEFAULT_MAX_NO_PROGRESS_NUDGES: usize = 2;
const MAX_NO_PROGRESS_MESSAGE_CHARS: usize = 500;
const MAX_NO_PROGRESS_TOOL_ERROR_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressLimit {
    Turns,
    Window { secs: u64 },
    Reminders,
    EmptyResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoProgressDetail {
    pub limit: ProgressLimit,
    pub turns: usize,
    pub failed_edits: usize,
    pub last_tool_error: Option<String>,
}

impl std::fmt::Display for ProgressLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Turns => write!(
                f,
                "{MAX_TURNS_WITHOUT_EDIT} model turns passed without an edit"
            ),
            Self::Window { secs } => {
                write!(f, "the {secs}s inactivity window passed without an edit")
            }
            Self::Reminders => f.write_str("the model stopped again after the last reminder"),
            Self::EmptyResponse => f.write_str("the model returned an empty response"),
        }
    }
}

impl std::fmt::Display for NoProgressDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Ended by: {}. Model turns used: {}. Failed edits: {}.",
            self.limit, self.turns, self.failed_edits
        )?;
        match &self.last_tool_error {
            Some(error) => write!(f, " Last tool error: {error}"),
            None => Ok(()),
        }
    }
}

fn last_message_suffix(message: &str) -> String {
    if message.is_empty() {
        String::new()
    } else {
        format!(" Last message: {message}")
    }
}

/// Errors that can occur in the agent
#[derive(Error, Debug)]
pub enum AgentError {
    #[error("Agent state error: {message}")]
    StateError {
        message: String,
        iterations_completed: usize,
        tool_calls_made: Vec<ToolCallRecord>,
        conversation_snapshot: Vec<ChatMessage>,
        last_agent_state: AgentState,
    },
    #[error("Task completion check failed: {message}")]
    TaskCheckFailed {
        message: String,
        iterations_completed: usize,
        tool_calls_made: Vec<ToolCallRecord>,
        conversation_snapshot: Vec<ChatMessage>,
        last_agent_state: AgentState,
    },
    #[error("Maximum iterations exceeded after {iterations_completed} iterations")]
    MaxIterationsExceeded {
        iterations_completed: usize,
        tool_calls_made: Vec<ToolCallRecord>,
        conversation_snapshot: Vec<ChatMessage>,
        last_agent_state: AgentState,
    },
    #[error("Wall-clock limit of {limit_secs}s exceeded after {iterations_completed} iterations")]
    WallClockExceeded {
        limit_secs: u64,
        iterations_completed: usize,
        tool_calls_made: Vec<ToolCallRecord>,
        conversation_snapshot: Vec<ChatMessage>,
        last_agent_state: AgentState,
    },
    #[error("Agent made no progress: it changed no files before it gave up, after {nudges} reminder(s). {detail}{}", last_message_suffix(.last_message))]
    NoProgress {
        nudges: usize,
        detail: Box<NoProgressDetail>,
        last_message: String,
        iterations_completed: usize,
        tool_calls_made: Vec<ToolCallRecord>,
        conversation_snapshot: Vec<ChatMessage>,
        last_agent_state: AgentState,
    },
}

impl AgentError {
    pub fn diagnostics(&self) -> (&[ToolCallRecord], &[ChatMessage], usize, &AgentState) {
        match self {
            AgentError::StateError {
                tool_calls_made,
                conversation_snapshot,
                iterations_completed,
                last_agent_state,
                ..
            } => (
                tool_calls_made,
                conversation_snapshot,
                *iterations_completed,
                last_agent_state,
            ),
            AgentError::TaskCheckFailed {
                tool_calls_made,
                conversation_snapshot,
                iterations_completed,
                last_agent_state,
                ..
            } => (
                tool_calls_made,
                conversation_snapshot,
                *iterations_completed,
                last_agent_state,
            ),
            AgentError::MaxIterationsExceeded {
                tool_calls_made,
                conversation_snapshot,
                iterations_completed,
                last_agent_state,
            }
            | AgentError::WallClockExceeded {
                tool_calls_made,
                conversation_snapshot,
                iterations_completed,
                last_agent_state,
                ..
            }
            | AgentError::NoProgress {
                tool_calls_made,
                conversation_snapshot,
                iterations_completed,
                last_agent_state,
                ..
            } => (
                tool_calls_made,
                conversation_snapshot,
                *iterations_completed,
                last_agent_state,
            ),
        }
    }
}

pub type AgentResult<T> = Result<T, AgentError>;

fn bare_state_error(message: impl Into<String>) -> AgentError {
    AgentError::StateError {
        message: message.into(),
        iterations_completed: 0,
        tool_calls_made: vec![],
        conversation_snapshot: vec![],
        last_agent_state: AgentState::PlanningEntityModification,
    }
}

fn bare_task_check_failed(message: impl Into<String>) -> AgentError {
    AgentError::TaskCheckFailed {
        message: message.into(),
        iterations_completed: 0,
        tool_calls_made: vec![],
        conversation_snapshot: vec![],
        last_agent_state: AgentState::PlanningEntityModification,
    }
}

fn bare_max_iterations(iterations_completed: usize) -> AgentError {
    AgentError::MaxIterationsExceeded {
        iterations_completed,
        tool_calls_made: vec![],
        conversation_snapshot: vec![],
        last_agent_state: AgentState::PlanningEntityModification,
    }
}

/// State of the agent in the control loop
///
/// States and transitions mirror the Harness Control Flow in ARCHITECTURE.md:
///
/// ```text
/// App State 1 → EnrichingEntities → PlanningEntityModification
///                                     → PerformingEntityModification
///                                       → UpdatingEntities
///                                         → CheckingTaskCompletion
///                                           ├─ Yes → Completed
///                                           └─ No  → EntityModificationDecision
///                                                     ├─ Query → QueryingEntities → EntityModificationDecision
///                                                     └─ Plan  → PlanningEntityModification
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    /// Entity Enrichment: scan/enrich entities from application state (ARCHITECTURE.md)
    EnrichingEntities,
    /// Plan Entity Modification: analyse user request and create execution plan (ARCHITECTURE.md)
    PlanningEntityModification,
    /// Perform Entity Modification: execute the planned modification (ARCHITECTURE.md)
    PerformingEntityModification,
    /// Update Entities: commit entity changes to the store (ARCHITECTURE.md)
    UpdatingEntities,
    /// Task Complete? decision point (ARCHITECTURE.md)
    CheckingTaskCompletion,
    /// Entity Modification Decision: decide whether to query or plan (ARCHITECTURE.md)
    EntityModificationDecision,
    /// Query Entities (RAG): retrieve additional context (ARCHITECTURE.md)
    QueryingEntities,
    /// Task completed successfully → Application State 2 (ARCHITECTURE.md)
    Completed,
    /// Error state
    Error(String),
}

/// Configuration for the agent
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub max_iterations: usize,
    pub verbose: bool,
    pub system_prompt: String,
    pub model_name: String,
    pub max_no_progress_nudges: usize,
    pub max_inactivity: Option<std::time::Duration>,
    pub context_budget_chars: Option<usize>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_iterations: 100,
            verbose: false,
            system_prompt: String::new(),
            model_name: DEFAULT_MODEL.to_string(),
            max_no_progress_nudges: DEFAULT_MAX_NO_PROGRESS_NUDGES,
            max_inactivity: None,
            context_budget_chars: None,
        }
    }
}

pub const INACTIVITY_ENV: &str = "NANNA_MAX_INACTIVITY_SECS";
pub const DEFAULT_INACTIVITY_SECS: u64 = 2700;
const MAX_INACTIVITY_SECS: u64 = 86_400;

pub fn inactivity_window_from(value: Option<&str>) -> Result<Option<std::time::Duration>, String> {
    let Some(raw) = value else {
        return Ok(Some(std::time::Duration::from_secs(
            DEFAULT_INACTIVITY_SECS,
        )));
    };
    let secs: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{INACTIVITY_ENV} must be a whole number of seconds, got `{raw}`"))?;
    if secs > MAX_INACTIVITY_SECS {
        return Err(format!(
            "{INACTIVITY_ENV} must be between 0 and {MAX_INACTIVITY_SECS} seconds, got {secs}"
        ));
    }
    Ok((secs > 0).then(|| std::time::Duration::from_secs(secs)))
}

pub fn inactivity_window_from_env() -> Option<std::time::Duration> {
    match inactivity_window_from(std::env::var(INACTIVITY_ENV).ok().as_deref()) {
        Ok(window) => window,
        Err(e) => {
            tracing::error!(error = %e, "ignoring invalid inactivity setting; using the default");
            Some(std::time::Duration::from_secs(DEFAULT_INACTIVITY_SECS))
        }
    }
}

/// Context for the agent's execution
#[derive(Debug, Clone)]
pub struct AgentContext {
    pub user_prompt: String,
    pub conversation_history: Vec<ChatMessage>,
    pub app_state_id: String,
}

/// Result of running the agent
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunResult {
    /// Final state of the agent
    pub final_state: AgentState,
    /// Number of iterations executed
    pub iterations: usize,
    /// Whether the task was completed successfully
    pub task_completed: bool,
    /// Summary of the result from the last assistant message
    pub result_summary: String,
    /// All tool calls made during this run
    pub tool_calls_made: Vec<ToolCallRecord>,
    /// Snapshot of the full conversation
    pub conversation_snapshot: Vec<ChatMessage>,
    /// Aggregated token usage across all LLM calls. `None` when the
    /// entity-based loop ran without an LLM provider.
    pub token_usage: Option<Usage>,
    /// Every call the tool registry refused under its identity scope, in
    /// order. Empty when the run was not scoped.
    #[serde(default)]
    pub denials: Vec<ScopeDenial>,
    /// Every effectful action the action auditor reviewed, allowed or not,
    /// in order. Empty when the run carried no action gate.
    #[serde(default)]
    pub action_audit: Vec<ActionAuditLogEntry>,
}

/// Whether a tool dispatch outcome is the action auditor halting the task,
/// rather than a `Block` the agent may simply adapt to.
fn is_escalation(outcome: &crate::tools::ToolResult<serde_json::Value>) -> bool {
    matches!(
        outcome,
        Err(ToolError::ActionDenied(ActionDenied::Escalate { .. }))
    )
}

fn extract_tool_calls_from_history(
    history: &[ChatMessage],
    registry: Option<&ToolRegistry>,
) -> Vec<ToolCallRecord> {
    let mut records: Vec<ToolCallRecord> = Vec::new();
    let mut unanswered: Vec<usize> = Vec::new();

    for msg in history {
        if msg.role == MessageRole::Assistant {
            if let Some(tool_calls) = &msg.tool_calls {
                for tc in tool_calls {
                    let tool_name = tc.function.name.clone();
                    let effect = registry
                        .and_then(|r| r.effect_class_of(&tool_name))
                        .map(EffectRecord::new);
                    unanswered.push(records.len());
                    records.push(ToolCallRecord {
                        tool_name,
                        arguments: tc.function.arguments.clone(),
                        call_id: tc.id.clone(),
                        result: String::new(),
                        effect,
                    });
                }
            }
        }
        if msg.role == MessageRole::Tool {
            if let (Some(call_id), Some(content)) = (&msg.tool_call_id, &msg.content) {
                let pending = unanswered
                    .iter()
                    .position(|&i| records[i].call_id == *call_id);
                if let Some(pos) = pending {
                    let idx = unanswered.remove(pos);
                    records[idx].result = content.clone();
                }
            }
        }
    }

    records
}

fn extract_result_summary(history: &[ChatMessage]) -> String {
    history
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::Assistant && m.tool_calls.is_none())
        .and_then(|m| m.content.as_deref())
        .unwrap_or("")
        .to_string()
}

fn log_context_estimate(estimated_chars: usize, response: &ChatResponse) {
    tracing::info!(
        estimated_chars,
        estimated_tokens = estimated_chars / history_fit::CHARS_PER_TOKEN,
        prompt_tokens = response.usage.as_ref().map(|usage| usage.prompt_tokens),
        "context estimate"
    );
}

/// Agent control loop.
///
/// Generic over the backing entity store so that downstream callers can plug
/// in either the default [`InMemoryEntityStore`] or future persistent
/// backends (see issue #193). The default type parameter keeps the common
/// call sites unchanged.
pub struct AgentLoop<S: EntityStore + Send = InMemoryEntityStore> {
    state: AgentState,
    config: AgentConfig,
    iterations: usize,
    entity_store: S,
    performed_actions: usize,
    llm_provider: Option<Arc<dyn ModelProvider>>,
    plan_cache: Option<String>,
    tool_registry: Option<ToolRegistry>,
    conversation_history: Vec<ChatMessage>,
    progress_counter: Option<Arc<AtomicUsize>>,
    state_history: Vec<AgentState>,
    progress: ProgressGuard,
    history_fit: history_fit::HistoryFit,
}

#[derive(Debug)]
struct ProgressGuard {
    write_calls: usize,
    nudges: usize,
    refused: bool,
    last_progress: tokio::time::Instant,
    turns_since_edit: usize,
    cut_off: bool,
    failed_edits: usize,
    last_tool_error: Option<String>,
    failed_calls: Vec<FailedCall>,
}

#[derive(Debug)]
struct FailedCall {
    name: String,
    arguments: serde_json::Value,
    error: String,
}

impl Default for ProgressGuard {
    fn default() -> Self {
        Self {
            write_calls: 0,
            nudges: 0,
            refused: false,
            last_progress: tokio::time::Instant::now(),
            turns_since_edit: 0,
            cut_off: false,
            failed_edits: 0,
            last_tool_error: None,
            failed_calls: Vec::new(),
        }
    }
}

enum StopVerdict {
    Accept,
    Nudge,
    GiveUp,
}

fn is_refusal(text: &str) -> bool {
    let head = text.trim_start();
    head.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("CANNOT:"))
}

fn bounded_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

impl AgentLoop<InMemoryEntityStore> {
    /// Create a new agent loop with the default in-memory entity store.
    pub fn new(config: AgentConfig) -> Self {
        Self::with_entity_store(config, InMemoryEntityStore::new())
    }
}

impl<S: EntityStore + Send> AgentLoop<S> {
    /// Create a new agent loop with a provided entity store
    pub fn with_entity_store(config: AgentConfig, entity_store: S) -> Self {
        Self {
            state: AgentState::EnrichingEntities,
            config,
            iterations: 0,
            entity_store,
            performed_actions: 0,
            llm_provider: None,
            plan_cache: None,
            tool_registry: None,
            conversation_history: Vec::new(),
            progress_counter: None,
            state_history: Vec::new(),
            progress: ProgressGuard::default(),
            history_fit: history_fit::HistoryFit::default(),
        }
    }

    /// Create a new agent loop with entity store and LLM provider
    pub fn with_llm(
        config: AgentConfig,
        entity_store: S,
        llm_provider: Arc<dyn ModelProvider>,
    ) -> Self {
        Self {
            llm_provider: Some(llm_provider),
            ..Self::with_entity_store(config, entity_store)
        }
    }

    /// Create a new agent loop with entity store, LLM provider, and tool registry
    pub fn with_tools(
        config: AgentConfig,
        entity_store: S,
        llm_provider: Arc<dyn ModelProvider>,
        tool_registry: ToolRegistry,
    ) -> Self {
        Self {
            tool_registry: Some(tool_registry),
            ..Self::with_llm(config, entity_store, llm_provider)
        }
    }

    pub fn set_progress_counter(&mut self, counter: Arc<AtomicUsize>) {
        self.progress_counter = Some(counter);
    }

    /// Attach a tool registry to the agent loop.
    pub fn set_tool_registry(&mut self, registry: ToolRegistry) {
        self.tool_registry = Some(registry);
    }

    pub fn conversation_history(&self) -> &[ChatMessage] {
        &self.conversation_history
    }

    /// Get the current state
    pub fn state(&self) -> &AgentState {
        &self.state
    }

    /// Get reference to entity store
    pub fn entity_store(&self) -> &S {
        &self.entity_store
    }

    /// Get mutable reference to entity store
    pub fn entity_store_mut(&mut self) -> &mut S {
        &mut self.entity_store
    }

    /// Get reference to tool registry if present
    pub fn tool_registry(&self) -> Option<&ToolRegistry> {
        self.tool_registry.as_ref()
    }

    /// Get the history of state transitions
    pub fn state_history(&self) -> &[AgentState] {
        &self.state_history
    }

    fn tool_call_records(&self, history: &[ChatMessage]) -> Vec<ToolCallRecord> {
        extract_tool_calls_from_history(history, self.tool_registry.as_ref())
    }

    fn scope_denials(&self) -> Vec<ScopeDenial> {
        match &self.tool_registry {
            Some(registry) => registry.denials(),
            None => Vec::new(),
        }
    }

    fn action_audit(&self) -> Vec<ActionAuditLogEntry> {
        match self.tool_registry.as_ref() {
            Some(registry) => registry.action_reviews(),
            None => Vec::new(),
        }
    }

    fn tool_names_where(&self, keep: impl Fn(crate::effects::EffectClass) -> bool) -> Vec<String> {
        match &self.tool_registry {
            Some(registry) => registry
                .by_class()
                .into_iter()
                .filter(|(class, _)| keep(*class))
                .flat_map(|(_, names)| names.into_iter().map(str::to_string))
                .collect(),
            None => Vec::new(),
        }
    }

    fn write_tool_names(&self) -> Vec<String> {
        let mut names = self.tool_names_where(|class| class > crate::effects::EffectClass::None);
        names.retain(|name| FILE_EDIT_TOOLS.contains(&name.as_str()));
        names.sort_by_key(|name| FILE_EDIT_TOOLS.iter().position(|t| t == name));
        names
    }

    fn is_guarded(&self) -> bool {
        !self.progress.refused
            && self.progress.write_calls == 0
            && !self.write_tool_names().is_empty()
            && !self.reaches_repository()
    }

    fn reaches_repository(&self) -> bool {
        !self
            .tool_names_where(|class| class >= crate::effects::EffectClass::Repository)
            .is_empty()
    }

    fn read_tool_names(&self) -> Vec<String> {
        self.tool_names_where(|class| class == crate::effects::EffectClass::None)
    }

    fn reset_progress(&mut self) {
        self.progress = ProgressGuard::default();
    }

    fn start_perform_pass(&mut self) {
        if std::mem::take(&mut self.progress.cut_off) {
            self.progress.turns_since_edit = 0;
            self.progress.last_progress = tokio::time::Instant::now();
        }
    }

    fn cutoff(&self) -> Option<ProgressLimit> {
        if self.progress.turns_since_edit >= MAX_TURNS_WITHOUT_EDIT {
            return Some(ProgressLimit::Turns);
        }
        self.config
            .max_inactivity
            .filter(|window| self.progress.last_progress.elapsed() >= *window)
            .map(|window| ProgressLimit::Window {
                secs: window.as_secs(),
            })
    }

    fn stop_limit(&self) -> ProgressLimit {
        match self.config.max_inactivity {
            Some(window) => ProgressLimit::Window {
                secs: window.as_secs(),
            },
            None => ProgressLimit::Reminders,
        }
    }

    fn require_an_edit(&self, limit: ProgressLimit) -> AgentResult<()> {
        if self.is_guarded() {
            let last = extract_result_summary(&self.conversation_history);
            return Err(self.no_progress_error(limit, &last));
        }
        Ok(())
    }

    fn note_tool_call(&mut self, name: &str, succeeded: bool) {
        let writes = succeeded
            && FILE_EDIT_TOOLS.contains(&name)
            && self
                .tool_registry
                .as_ref()
                .and_then(|registry| registry.effect_class_of(name))
                .is_some_and(|class| class > crate::effects::EffectClass::None);
        if !succeeded && FILE_EDIT_TOOLS.contains(&name) {
            self.progress.failed_edits += 1;
        }
        if writes {
            self.progress.write_calls += 1;
            self.progress.turns_since_edit = 0;
            self.progress.last_progress = tokio::time::Instant::now();
        }
    }

    fn answer_tool_call(
        &mut self,
        name: &str,
        arguments: &serde_json::Value,
        outcome: &crate::tools::ToolResult<serde_json::Value>,
    ) -> String {
        self.note_tool_call(name, outcome.is_ok());
        let Err(error) = outcome else {
            return tool_output::render(name, outcome);
        };
        let error = error.to_string();
        self.progress.last_tool_error =
            Some(bounded_chars(&error, MAX_NO_PROGRESS_TOOL_ERROR_CHARS));
        let earlier = self
            .progress
            .failed_calls
            .iter_mut()
            .find(|call| call.name == name && call.arguments == *arguments);
        match earlier {
            Some(call) if call.error == error => return tool_output::render_repeat(&error),
            Some(call) => call.error = error,
            None => self.progress.failed_calls.push(FailedCall {
                name: name.to_string(),
                arguments: arguments.clone(),
                error,
            }),
        }
        tool_output::render(name, outcome)
    }

    fn nudge_text(&self) -> String {
        let writers = self.write_tool_names().join(", ");
        let readers = self.read_tool_names().join(", ");
        format!(
            "You have not changed any files. Do not describe what you will do. \
             Call a tool now. To change files use: {writers}. To inspect the code first use: {readers}. \
             If the task truly cannot be done, answer with exactly one sentence starting with `CANNOT:` that says why."
        )
    }

    fn judge_stop(&mut self, text: &str) -> StopVerdict {
        if !self.is_guarded() {
            return StopVerdict::Accept;
        }
        if is_refusal(text) {
            self.progress.refused = true;
            return StopVerdict::Accept;
        }
        let may_nudge = match self.config.max_inactivity {
            Some(window) => self.progress.last_progress.elapsed() < window,
            None => self.progress.nudges < self.config.max_no_progress_nudges,
        };
        if may_nudge {
            self.progress.nudges += 1;
            let nudge = self.nudge_text();
            self.conversation_history.push(ChatMessage::user(nudge));
            return StopVerdict::Nudge;
        }
        StopVerdict::GiveUp
    }

    fn no_progress_error(&self, limit: ProgressLimit, last_message: &str) -> AgentError {
        self.enrich_error(AgentError::NoProgress {
            nudges: self.progress.nudges,
            detail: Box::new(NoProgressDetail {
                limit,
                turns: self.progress.turns_since_edit,
                failed_edits: self.progress.failed_edits,
                last_tool_error: self.progress.last_tool_error.clone(),
            }),
            last_message: bounded_chars(last_message.trim(), MAX_NO_PROGRESS_MESSAGE_CHARS),
            iterations_completed: self.iterations,
            tool_calls_made: vec![],
            conversation_snapshot: vec![],
            last_agent_state: AgentState::PlanningEntityModification,
        })
    }

    pub fn wall_clock_exceeded(&self, limit_secs: u64) -> AgentError {
        AgentError::WallClockExceeded {
            limit_secs,
            iterations_completed: self.iterations,
            tool_calls_made: self.tool_call_records(&self.conversation_history),
            conversation_snapshot: self.conversation_history.clone(),
            last_agent_state: self.state.clone(),
        }
    }

    fn enrich_error(&self, error: AgentError) -> AgentError {
        let tool_calls = self.tool_call_records(&self.conversation_history);
        let conversation = self.conversation_history.clone();
        let state = self.state.clone();
        let iterations = self.iterations;
        match error {
            AgentError::StateError { message, .. } => AgentError::StateError {
                message,
                iterations_completed: iterations,
                tool_calls_made: tool_calls,
                conversation_snapshot: conversation,
                last_agent_state: state,
            },
            AgentError::TaskCheckFailed { message, .. } => AgentError::TaskCheckFailed {
                message,
                iterations_completed: iterations,
                tool_calls_made: tool_calls,
                conversation_snapshot: conversation,
                last_agent_state: state,
            },
            AgentError::MaxIterationsExceeded {
                iterations_completed,
                ..
            } => AgentError::MaxIterationsExceeded {
                iterations_completed,
                tool_calls_made: tool_calls,
                conversation_snapshot: conversation,
                last_agent_state: state,
            },
            AgentError::WallClockExceeded {
                limit_secs,
                iterations_completed,
                ..
            } => AgentError::WallClockExceeded {
                limit_secs,
                iterations_completed,
                tool_calls_made: tool_calls,
                conversation_snapshot: conversation,
                last_agent_state: state,
            },
            AgentError::NoProgress {
                nudges,
                detail,
                last_message,
                iterations_completed,
                ..
            } => AgentError::NoProgress {
                nudges,
                detail,
                last_message,
                iterations_completed,
                tool_calls_made: tool_calls,
                conversation_snapshot: conversation,
                last_agent_state: state,
            },
        }
    }

    fn extract_response_content(response: &ChatResponse) -> &str {
        response
            .choices
            .first()
            .and_then(|c| c.message.content.as_deref())
            .unwrap_or("")
    }

    /// Run the agent loop with the given context.
    ///
    /// Flows through the architectural state machine:
    /// Planning → CheckingCompletion → Deciding → Querying/Performing → loop
    /// When both a tool registry and LLM provider are present, the
    /// `PerformingEntityModification` state dispatches to `run_tool_loop`.
    pub async fn run(&mut self, context: AgentContext) -> AgentResult<AgentRunResult> {
        self.iterations = 0;
        self.state_history.clear();
        self.reset_progress();

        // Initialize conversation history from context
        self.conversation_history.clear();
        self.history_fit = history_fit::HistoryFit::default();
        if !self.config.system_prompt.is_empty() {
            let sp = self.config.system_prompt.clone();
            self.conversation_history.push(ChatMessage::system(&sp));
        }
        for msg in &context.conversation_history {
            self.conversation_history.push(msg.clone());
        }

        loop {
            if self.iterations >= self.config.max_iterations {
                return Err(self.enrich_error(bare_max_iterations(self.iterations)));
            }

            if self.config.verbose {
                tracing::info!("Agent iteration {}: {:?}", self.iterations, self.state);
            }

            if self.state == AgentState::Completed {
                let task_description = context.user_prompt.clone();
                let conversation = self.conversation_history.clone();
                let tool_calls_made = self.tool_call_records(&conversation);
                let result_summary = extract_result_summary(&conversation);
                let model_used = self.config.model_name.clone();
                let entity = ContextEntity::new(
                    task_description,
                    conversation.clone(),
                    tool_calls_made.clone(),
                    result_summary.clone(),
                    model_used,
                );
                if let Err(e) = self.entity_store.store(Box::new(entity)).await {
                    tracing::warn!("Failed to store context entity: {}", e);
                }
                let denials = self.scope_denials();
                let action_audit = self.action_audit();
                return Ok(AgentRunResult {
                    final_state: self.state.clone(),
                    iterations: self.iterations,
                    task_completed: true,
                    result_summary,
                    tool_calls_made,
                    conversation_snapshot: conversation,
                    token_usage: None,
                    denials,
                    action_audit,
                });
            }

            if let AgentState::Error(msg) = self.state.clone() {
                return Err(self.enrich_error(bare_state_error(msg)));
            }

            match self.state.clone() {
                AgentState::EnrichingEntities => {
                    if let Err(e) = self.enrich_entities(&context).await {
                        return Err(self.enrich_error(e));
                    }
                    self.transition_to(AgentState::PlanningEntityModification);
                }
                AgentState::PlanningEntityModification => {
                    if let Err(e) = self.plan_entity_modification(&context).await {
                        return Err(self.enrich_error(e));
                    }
                    self.transition_to(AgentState::PerformingEntityModification);
                }
                AgentState::PerformingEntityModification => {
                    if let Err(e) = self.perform_entity_modification(&context).await {
                        return Err(self.enrich_error(e));
                    }
                    self.transition_to(AgentState::UpdatingEntities);
                }
                AgentState::UpdatingEntities => {
                    if let Err(e) = self.update_entities(&context).await {
                        return Err(self.enrich_error(e));
                    }
                    self.transition_to(AgentState::CheckingTaskCompletion);
                }
                AgentState::CheckingTaskCompletion => {
                    match self.check_task_completion(&context).await {
                        Ok(true) => self.transition_to(AgentState::Completed),
                        Ok(false) => self.transition_to(AgentState::EntityModificationDecision),
                        Err(e) => return Err(self.enrich_error(e)),
                    }
                }
                AgentState::EntityModificationDecision => {
                    match self.entity_modification_decision(&context).await {
                        Ok(true) => self.transition_to(AgentState::QueryingEntities),
                        Ok(false) => self.transition_to(AgentState::PlanningEntityModification),
                        Err(e) => return Err(self.enrich_error(e)),
                    }
                }
                AgentState::QueryingEntities => {
                    if let Err(e) = self.query_entities(&context).await {
                        return Err(self.enrich_error(e));
                    }
                    self.transition_to(AgentState::EntityModificationDecision);
                }
                AgentState::Completed | AgentState::Error(_) => unreachable!(),
            }

            self.iterations += 1;
            if let Some(ref counter) = self.progress_counter {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Transition to a new state
    fn transition_to(&mut self, new_state: AgentState) {
        debug_assert!(
            Self::is_legal_transition(&self.state, &new_state),
            "illegal state transition: {:?} -> {:?}",
            self.state,
            new_state
        );
        if self.config.verbose {
            tracing::debug!("State transition: {:?} → {:?}", self.state, new_state);
        }
        self.state_history.push(new_state.clone());
        self.state = new_state;
    }

    /// Check whether a state transition is legal according to ARCHITECTURE.md.
    ///
    /// ```text
    /// EnrichingEntities           → PlanningEntityModification
    /// PlanningEntityModification  → PerformingEntityModification
    /// PerformingEntityModification→ UpdatingEntities
    /// UpdatingEntities            → CheckingTaskCompletion
    /// CheckingTaskCompletion      → Completed | EntityModificationDecision
    /// EntityModificationDecision  → QueryingEntities | PlanningEntityModification
    /// QueryingEntities            → EntityModificationDecision
    /// ```
    ///
    /// Enforced at runtime in debug builds via `debug_assert!` in
    /// `transition_to`, and verified exhaustively by Kani in `kani_proofs`.
    fn is_legal_transition(from: &AgentState, to: &AgentState) -> bool {
        use AgentState::*;
        matches!(
            (from, to),
            (EnrichingEntities, PlanningEntityModification)
                | (PlanningEntityModification, PerformingEntityModification)
                | (PerformingEntityModification, UpdatingEntities)
                | (UpdatingEntities, CheckingTaskCompletion)
                | (CheckingTaskCompletion, Completed)
                | (CheckingTaskCompletion, EntityModificationDecision)
                | (EntityModificationDecision, QueryingEntities)
                | (EntityModificationDecision, PlanningEntityModification)
                | (QueryingEntities, EntityModificationDecision)
                | (_, Error(_))
        )
    }

    /// Call LLM with retry logic and exponential backoff
    async fn call_llm_with_retry(
        &self,
        provider: &Arc<dyn ModelProvider>,
        request: ChatRequest,
        operation: &str,
    ) -> AgentResult<ChatResponse> {
        use model::judge::JudgeConfig;

        let judge_config = JudgeConfig::default();

        for attempt in 0..judge_config.max_retries {
            match provider.chat(request.clone()).await {
                Ok(response) => return Ok(response),
                Err(e) => {
                    if attempt < judge_config.max_retries - 1 {
                        let delay = judge_config.calculate_retry_delay(attempt);
                        if self.config.verbose {
                            tracing::warn!(
                                "LLM {} failed (attempt {}), retrying in {:?}: {}",
                                operation,
                                attempt + 1,
                                delay,
                                e
                            );
                        }
                        tokio::time::sleep(delay).await;
                    } else {
                        return Err(bare_state_error(format!(
                            "LLM {} failed after {} attempts: {}",
                            operation, judge_config.max_retries, e
                        )));
                    }
                }
            }
        }
        unreachable!()
    }

    /// Validate LLM response meets basic criteria
    fn validate_llm_response(&self, response: &str, expected_keywords: &[&str]) -> bool {
        if response.trim().is_empty() || response.len() > MAX_LLM_RESPONSE_LENGTH {
            return false;
        }

        if !expected_keywords.is_empty() {
            let response_upper = response.to_uppercase();
            expected_keywords
                .iter()
                .any(|kw| response_upper.contains(&kw.to_uppercase()))
        } else {
            true
        }
    }

    /// Entity Enrichment (ARCHITECTURE.md) — scan and enrich entities from
    /// the current application state via RAG before planning.
    async fn enrich_entities(&mut self, context: &AgentContext) -> AgentResult<()> {
        if self.config.verbose {
            tracing::info!("Enriching entities for prompt: {}", context.user_prompt);
        }

        let query_results = rag::query_entities(
            &self.entity_store,
            &context.user_prompt,
            Some(DEFAULT_PLANNING_RAG_LIMIT),
        )
        .await
        .map_err(|e| bare_state_error(format!("RAG query failed: {}", e)))?;

        if self.config.verbose {
            tracing::info!("Found {} relevant entities", query_results.len());
            for result in &query_results {
                tracing::debug!(
                    "  - {} (type: {:?}, relevance: {:.2})",
                    result.entity_id,
                    result.entity_type,
                    result.relevance
                );
            }
        }

        // Store enrichment results for use by the planning step
        if !query_results.is_empty() {
            let summary = format!(
                "Found {} relevant entities: {}",
                query_results.len(),
                query_results
                    .iter()
                    .take(3)
                    .map(|r| format!("{:?}", r.entity_type))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            self.plan_cache = Some(summary);
        }

        Ok(())
    }

    /// Plan Entity Modification (ARCHITECTURE.md) — analyse user request and
    /// create an execution plan using the LLM and enriched entity context.
    async fn plan_entity_modification(&mut self, context: &AgentContext) -> AgentResult<()> {
        if self.config.verbose {
            tracing::info!(
                "Planning entity modification for prompt: {}",
                context.user_prompt
            );
        }

        if let Some(provider) = &self.llm_provider {
            use crate::entities::EntityQuery;

            let entity_count = self
                .entity_store
                .query(&EntityQuery::default())
                .await
                .map_err(|e| bare_state_error(format!("Failed to query entities: {}", e)))?
                .len();

            let enrichment_summary = self.plan_cache.as_deref().unwrap_or("No enrichment data");

            let editors = self.write_tool_names();
            let mut readers = self.read_tool_names();
            readers.sort();
            let mut others =
                self.tool_names_where(|class| class > crate::effects::EffectClass::None);
            others.retain(|name| !editors.contains(name));
            others.sort();

            let prompt_text = prompts::PlanningPrompt::build_with_tools(
                &context.user_prompt,
                entity_count,
                enrichment_summary,
                &editors,
                &readers,
                &others,
            );

            let request = ChatRequest::new(
                &self.config.model_name,
                vec![ChatMessage::user(&prompt_text)],
            )
            .with_temperature(PLANNING_TEMPERATURE);

            let response = self
                .call_llm_with_retry(provider, request, "planning")
                .await?;

            if response.choices.is_empty() {
                return Err(bare_state_error(
                    "LLM returned empty choices array for planning",
                ));
            }

            self.plan_cache = response.choices[0].message.content.clone();

            if self.config.verbose {
                tracing::info!("LLM Plan: {:?}", self.plan_cache);
            }
        }

        Ok(())
    }

    /// Task Complete? (ARCHITECTURE.md) — determine whether the user's
    /// request has been fully satisfied.
    async fn check_task_completion(&self, context: &AgentContext) -> AgentResult<bool> {
        if self.progress.refused || self.progress.write_calls > 0 {
            return Ok(true);
        }
        if let Some(provider) = &self.llm_provider {
            use crate::entities::EntityQuery;

            let entities = self
                .entity_store
                .query(&EntityQuery::default())
                .await
                .map_err(|e| bare_task_check_failed(format!("Failed to query entities: {}", e)))?;

            let entity_summary: Vec<String> = entities
                .iter()
                .map(|e| format!("{:?}", e.entity_type))
                .collect();

            let prompt_text = prompts::CompletionPrompt::build(
                &context.user_prompt,
                self.performed_actions,
                &entity_summary,
            );

            let request = ChatRequest::new(
                &self.config.model_name,
                vec![ChatMessage::user(&prompt_text)],
            )
            .with_temperature(COMPLETION_TEMPERATURE);

            let response = self
                .call_llm_with_retry(provider, request, "completion check")
                .await?;

            if response.choices.is_empty() {
                if self.config.verbose {
                    tracing::warn!("LLM returned empty choices, falling back to action count");
                }
                return Ok(self.performed_actions > 0);
            }

            let status_text = Self::extract_response_content(&response);

            if !self.validate_llm_response(status_text, &["COMPLETE", "INCOMPLETE"]) {
                if self.config.verbose {
                    tracing::warn!("Invalid completion response, falling back to action count");
                }
                return Ok(self.performed_actions > 0);
            }

            match prompts::CompletionPrompt::parse_response(status_text) {
                Some(true) => Ok(true),
                Some(false) => Ok(false),
                None => {
                    if self.config.verbose {
                        tracing::warn!("Ambiguous completion status, falling back");
                    }
                    Ok(self.performed_actions > 0)
                }
            }
        } else {
            Ok(self.performed_actions > 0)
        }
    }

    /// Entity Modification Decision (ARCHITECTURE.md) — decide whether to
    /// query for more context (true) or proceed to plan (false).
    async fn entity_modification_decision(&self, context: &AgentContext) -> AgentResult<bool> {
        if let Some(provider) = &self.llm_provider {
            use crate::entities::EntityQuery;

            let plan = self.plan_cache.as_deref().unwrap_or("No plan yet");
            let entity_count = self
                .entity_store
                .query(&EntityQuery::default())
                .await
                .map_err(|e| bare_state_error(format!("Failed to query entities: {}", e)))?
                .len();

            let prompt_text = prompts::DecisionPrompt::build(
                &context.user_prompt,
                plan,
                entity_count,
                self.performed_actions,
            );

            let request = ChatRequest::new(
                &self.config.model_name,
                vec![ChatMessage::user(&prompt_text)],
            )
            .with_temperature(DECISION_TEMPERATURE);

            let response = self
                .call_llm_with_retry(provider, request, "decision")
                .await?;

            if response.choices.is_empty() {
                if self.config.verbose {
                    tracing::warn!("LLM returned empty choices, defaulting to PROCEED");
                }
                return Ok(false);
            }

            let decision_text = Self::extract_response_content(&response);

            if !self.validate_llm_response(decision_text, &["QUERY", "PROCEED"]) {
                if self.config.verbose {
                    tracing::warn!("Invalid decision response, defaulting to PROCEED");
                }
                return Ok(false);
            }

            match prompts::DecisionPrompt::parse_response(decision_text) {
                Some(true) => Ok(true),
                Some(false) => Ok(false),
                None => {
                    if self.config.verbose {
                        tracing::warn!("Ambiguous decision, defaulting to PROCEED");
                    }
                    Ok(false)
                }
            }
        } else {
            Ok(false)
        }
    }

    /// Query Entities / RAG (ARCHITECTURE.md) — retrieve additional entity
    /// context to inform the next modification decision.
    async fn query_entities(&self, context: &AgentContext) -> AgentResult<()> {
        let results = rag::query_entities(
            &self.entity_store,
            &context.user_prompt,
            Some(DEFAULT_QUERY_RAG_LIMIT),
        )
        .await
        .map_err(|e| bare_state_error(format!("RAG query failed: {}", e)))?;

        if self.config.verbose {
            tracing::info!("Additional query found {} entities", results.len());
        }

        Ok(())
    }

    /// Perform Entity Modification (ARCHITECTURE.md) — execute the planned
    /// modification, dispatching to tool-based or MVP implementation.
    #[allow(deprecated)]
    async fn perform_entity_modification(&mut self, context: &AgentContext) -> AgentResult<()> {
        if self.llm_provider.is_some() && self.tool_registry.is_some() {
            let provider = self.llm_provider.as_ref().unwrap().clone();
            self.perform_entity_modification_with_tools(context, &provider)
                .await
        } else {
            self.perform_entity_modification_mvp(context).await
        }
    }

    /// Update Entities (ARCHITECTURE.md) — commit entity changes to the store
    /// after a modification has been performed. Currently a lightweight
    /// confirmation step; future versions may add validation or journaling.
    async fn update_entities(&mut self, _context: &AgentContext) -> AgentResult<()> {
        if self.config.verbose {
            tracing::info!(
                "Updating entities (performed_actions: {})",
                self.performed_actions
            );
        }

        // Entity mutations are currently applied inline during
        // perform_entity_modification. This step exists to match the
        // ARCHITECTURE.md flow and provide a hook for future validation,
        // journaling, or batched writes.
        Ok(())
    }

    /// MVP perform: create a GitRepository entity.
    ///
    /// Deprecated: Use `with_tools` constructor to get LLM-driven tool calling in
    /// the Performing state instead.
    #[deprecated(note = "Use with_tools constructor for LLM-driven performing")]
    async fn perform_entity_modification_mvp(&mut self, context: &AgentContext) -> AgentResult<()> {
        use crate::entities::git::types::GitRepository;

        self.performed_actions += 1;

        if self.config.verbose {
            tracing::info!("Performing action for: {}", context.user_prompt);
        }

        let new_entity = Box::new(GitRepository::new(String::new(), "main".to_string()));

        let entity_id = self
            .entity_store
            .store(new_entity)
            .await
            .map_err(|e| bare_state_error(format!("Failed to store entity: {}", e)))?;

        if self.config.verbose {
            tracing::info!("Created new entity: {}", entity_id);
        }

        Ok(())
    }

    /// Full tool-calling run loop — formerly used when tool_registry is set.
    ///
    /// Drive the agent via direct LLM tool-calling, bypassing the state machine.
    ///
    /// Used by the eval runner and tests that need to measure raw LLM iteration
    /// counts and token usage without the planning/completion-check overhead.
    pub async fn run_tool_loop(&mut self, context: AgentContext) -> AgentResult<AgentRunResult> {
        self.conversation_history.clear();
        self.history_fit = history_fit::HistoryFit::default();

        if !self.config.system_prompt.is_empty() {
            let sp = self.config.system_prompt.clone();
            self.conversation_history.push(ChatMessage::system(&sp));
        }

        for msg in context.conversation_history.iter().cloned() {
            self.conversation_history.push(msg);
        }

        let tool_defs = match self.tool_registry.as_ref() {
            Some(r) => r.get_definitions(),
            None => Vec::new(),
        };

        self.iterations = 0;
        self.reset_progress();
        let mut total_usage = Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        };

        while self.iterations < self.config.max_iterations {
            let model_name = self.config.model_name.clone();
            let (messages, estimated_chars) = self.history_for_request(&tool_defs);
            let request = ChatRequest::new(&model_name, messages).with_tools(tool_defs.clone());

            let provider = match self.llm_provider.clone() {
                Some(p) => p,
                None => return Err(self.enrich_error(bare_state_error("No provider configured"))),
            };

            let response = provider.chat(request).await.map_err(|e| {
                self.enrich_error(bare_state_error(format!("LLM call failed: {}", e)))
            })?;

            log_context_estimate(estimated_chars, &response);

            if response.choices.is_empty() {
                return Err(self.enrich_error(bare_state_error("Empty response from model")));
            }

            if let Some(ref u) = response.usage {
                total_usage.prompt_tokens += u.prompt_tokens;
                total_usage.completion_tokens += u.completion_tokens;
                total_usage.total_tokens += u.total_tokens;
            }

            let choice = response.choices.into_iter().next().unwrap();
            let finish_reason = choice.finish_reason.clone();
            let tool_calls = choice.message.tool_calls.clone();
            let stop_text = choice.message.content.clone().unwrap_or_default();
            self.conversation_history.push(choice.message);

            self.iterations += 1;
            self.progress.turns_since_edit += 1;
            if let Some(ref counter) = self.progress_counter {
                counter.fetch_add(1, Ordering::Relaxed);
            }

            let is_stop = matches!(finish_reason, Some(FinishReason::Stop) | None);
            let is_tool_calls = matches!(finish_reason, Some(FinishReason::ToolCalls));

            if is_stop {
                match self.judge_stop(&stop_text) {
                    StopVerdict::Accept => {
                        return Ok(self.complete_tool_loop(&context, total_usage).await)
                    }
                    StopVerdict::Nudge => continue,
                    StopVerdict::GiveUp => {
                        return Err(self.no_progress_error(self.stop_limit(), &stop_text))
                    }
                }
            }
            if !is_tool_calls {
                return Err(self.enrich_error(bare_state_error("Unexpected finish reason")));
            }
            self.dispatch_tool_calls(tool_calls).await?;
        }

        Err(self.enrich_error(bare_max_iterations(self.iterations)))
    }

    async fn complete_tool_loop(
        &mut self,
        context: &AgentContext,
        total_usage: Usage,
    ) -> AgentRunResult {
        self.state_history.push(AgentState::Completed);
        self.state = AgentState::Completed;
        let task_description = context.user_prompt.clone();
        let conversation = self.conversation_history.clone();
        let tool_calls_made = self.tool_call_records(&conversation);
        let result_summary = extract_result_summary(&conversation);
        let model_used = self.config.model_name.clone();
        let entity = ContextEntity::new(
            task_description,
            conversation.clone(),
            tool_calls_made.clone(),
            result_summary.clone(),
            model_used,
        );
        if let Err(e) = self.entity_store.store(Box::new(entity)).await {
            tracing::warn!("Failed to store context entity: {}", e);
        }
        let denials = self.scope_denials();
        let action_audit = self.action_audit();
        AgentRunResult {
            final_state: AgentState::Completed,
            iterations: self.iterations,
            task_completed: true,
            result_summary,
            tool_calls_made,
            conversation_snapshot: conversation,
            token_usage: Some(total_usage),
            denials,
            action_audit,
        }
    }

    fn history_for_request(&mut self, tool_defs: &[ToolDefinition]) -> (Vec<ChatMessage>, usize) {
        let schema_chars = serde_json::to_string(tool_defs).map_or(0, |text| text.chars().count());
        match self.config.context_budget_chars {
            Some(budget) => {
                let fitted = self.history_fit.fit(
                    &self.conversation_history,
                    budget.saturating_sub(schema_chars),
                );
                (fitted.messages, fitted.chars + schema_chars)
            }
            None => {
                let chars: usize = self
                    .conversation_history
                    .iter()
                    .map(history_fit::message_chars)
                    .sum();
                (self.conversation_history.clone(), chars + schema_chars)
            }
        }
    }

    /// Dispatch every tool call in `tool_calls` in order. A `Block` is fed
    /// back to the model as a tool-response error so the agent can adapt;
    /// an `Escalate` (the action auditor's own verdict, or the registry's
    /// own third-denial-in-this-task upgrade) still gets that tool-response
    /// so the transcript is complete, but then halts the run at this safe
    /// checkpoint rather than letting the loop continue.
    async fn dispatch_tool_calls(&mut self, tool_calls: Option<Vec<ToolCall>>) -> AgentResult<()> {
        let calls = match tool_calls {
            Some(c) => c,
            None => return Ok(()),
        };
        for tool_call in &calls {
            let name = tool_call.function.name.clone();
            let args = tool_call.function.arguments.clone();
            let call_id = tool_call.id.clone();
            let registry = match self.tool_registry.as_ref() {
                Some(r) => r,
                None => return Err(self.enrich_error(bare_state_error("No tool registry"))),
            };
            let outcome = registry.execute(&name, args.clone()).await;
            let escalated = is_escalation(&outcome);
            let response_content = self.answer_tool_call(&name, &args, &outcome);
            self.conversation_history
                .push(ChatMessage::tool_response(call_id, response_content));
            if escalated {
                let message = format!(
                    "action review escalated `{name}`; see action_audit in the task result"
                );
                return Err(self.enrich_error(bare_state_error(message)));
            }
        }
        Ok(())
    }

    /// Tool-calling perform helper: inner loop for the state-machine
    /// Perform Entity Modification step.
    ///
    /// Appends to the existing conversation history (set up by `run()`) rather than
    /// replacing it, so that the full architectural context is preserved.
    async fn perform_entity_modification_with_tools(
        &mut self,
        context: &AgentContext,
        provider: &Arc<dyn ModelProvider>,
    ) -> AgentResult<()> {
        let tool_defs = self.tool_registry.as_ref().unwrap().get_definitions();

        // Add plan context if available, rather than resetting the conversation
        self.history_fit.pin_plan(self.conversation_history.len());
        if let Some(plan) = &self.plan_cache {
            self.conversation_history.push(ChatMessage::user(format!(
                "Execute the following plan using the available tools: {}",
                plan
            )));
        } else {
            self.conversation_history
                .push(ChatMessage::user(&context.user_prompt));
        }

        self.start_perform_pass();
        loop {
            if let Some(limit) = self.cutoff() {
                self.require_an_edit(limit)?;
                self.progress.cut_off = true;
                break;
            }

            let (messages, estimated_chars) = self.history_for_request(&tool_defs);
            let request = ChatRequest::new(&self.config.model_name, messages)
                .with_tools(tool_defs.clone())
                .with_temperature(COMPLETION_TEMPERATURE);

            let response = self
                .call_llm_with_retry(provider, request, "perform")
                .await?;
            log_context_estimate(estimated_chars, &response);

            if response.choices.is_empty() {
                self.require_an_edit(ProgressLimit::EmptyResponse)?;
                break;
            }
            self.progress.turns_since_edit += 1;

            let choice = response.choices.into_iter().next().unwrap();

            let has_tool_calls = choice
                .message
                .tool_calls
                .as_ref()
                .map(|tc| !tc.is_empty())
                .unwrap_or(false);

            if has_tool_calls {
                let tool_calls = choice.message.tool_calls.clone().unwrap();
                self.conversation_history.push(choice.message.clone());

                for tc in &tool_calls {
                    let result = self
                        .tool_registry
                        .as_ref()
                        .unwrap()
                        .execute(&tc.function.name, tc.function.arguments.clone())
                        .await;
                    let escalated = is_escalation(&result);

                    let content =
                        self.answer_tool_call(&tc.function.name, &tc.function.arguments, &result);

                    self.conversation_history
                        .push(ChatMessage::tool_response(tc.id.clone(), content));

                    if escalated {
                        let name = tc.function.name.clone();
                        let message = format!(
                            "action review escalated `{name}`; see action_audit in the task result"
                        );
                        return Err(self.enrich_error(bare_state_error(message)));
                    }
                }
            } else {
                let stop_text = choice.message.content.clone().unwrap_or_default();
                self.conversation_history.push(choice.message);
                match self.judge_stop(&stop_text) {
                    StopVerdict::Accept => break,
                    StopVerdict::Nudge => continue,
                    StopVerdict::GiveUp => {
                        return Err(self.no_progress_error(self.stop_limit(), &stop_text))
                    }
                }
            }
        }

        self.performed_actions += 1;
        Ok(())
    }
}

/// Trait for components that can interact with the agent
#[async_trait]
pub trait AgentComponent: Send + Sync {
    /// Initialize the component
    async fn initialize(&mut self) -> AgentResult<()>;

    /// Process a step in the agent loop
    async fn process(&mut self, state: &AgentState) -> AgentResult<()>;

    /// Cleanup the component
    async fn cleanup(&mut self) -> AgentResult<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::git::types::GitRepository;
    use crate::entities::{EntityQuery, EntityStore, InMemoryEntityStore};
    use crate::tools::{EchoTool, ToolRegistry};
    use model::provider::{ModelError, ModelResult};
    use model::types::{
        ChatResponse, Choice, FinishReason, FunctionCall, MessageRole, ModelInfo, ToolCall, Usage,
    };
    use std::sync::Mutex;

    struct MockProvider {
        responses: Mutex<Vec<ChatResponse>>,
    }

    impl MockProvider {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses),
            })
        }
    }

    #[async_trait]
    impl ModelProvider for MockProvider {
        async fn chat(&self, _request: ChatRequest) -> ModelResult<ChatResponse> {
            let mut responses = self.responses.lock().unwrap();
            if responses.is_empty() {
                return Err(ModelError::Unknown {
                    message: "No more responses".to_string(),
                });
            }
            Ok(responses.remove(0))
        }

        async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn health_check(&self) -> ModelResult<()> {
            Ok(())
        }

        fn provider_name(&self) -> &'static str {
            "mock"
        }
    }

    fn plain_response(content: &str) -> ChatResponse {
        ChatResponse {
            choices: vec![Choice {
                message: ChatMessage {
                    role: MessageRole::Assistant,
                    content: Some(content.to_string()),
                    tool_calls: None,
                    tool_call_id: None,
                },
                finish_reason: Some(FinishReason::Stop),
            }],
            usage: None,
        }
    }

    fn tool_call_response(tool_name: &str, args: serde_json::Value) -> ChatResponse {
        ChatResponse {
            choices: vec![Choice {
                message: ChatMessage {
                    role: MessageRole::Assistant,
                    content: None,
                    tool_calls: Some(vec![ToolCall {
                        id: "call_0".to_string(),
                        function: FunctionCall {
                            name: tool_name.to_string(),
                            arguments: args,
                        },
                    }]),
                    tool_call_id: None,
                },
                finish_reason: Some(FinishReason::ToolCalls),
            }],
            usage: None,
        }
    }

    /// Wrap tool-loop responses with the state machine responses needed for
    /// EnrichingEntities → PlanningEntityModification → PerformingEntityModification →
    /// UpdatingEntities → CheckingTaskCompletion flow.
    fn wrap_with_state_machine_responses(tool_responses: Vec<ChatResponse>) -> Vec<ChatResponse> {
        // EnrichingEntities: no LLM call
        let mut responses = vec![
            plain_response("Plan: execute the task"), // PlanningEntityModification
        ];
        responses.extend(tool_responses); // PerformingEntityModification
                                          // UpdatingEntities: no LLM call
        responses.push(plain_response("COMPLETE - task done")); // CheckingTaskCompletion
        responses
    }

    fn scoped_write_registry(root: &std::path::Path) -> ToolRegistry {
        let mut identity = crate::identity::example();
        identity.scope.max_effect = crate::effects::EffectClass::Workspace;
        identity.scope.tools = vec!["write_file".parse().unwrap()];
        crate::tools::create_tool_registry_for(root, &identity).unwrap()
    }

    #[tokio::test]
    async fn test_tool_loop_reports_scope_denials_to_the_model_and_in_the_result() {
        let workspace = tempfile::tempdir().unwrap();
        let provider = MockProvider::new(vec![
            tool_call_response(
                "write_file",
                serde_json::json!({"path": "Cargo.toml", "content": "x"}),
            ),
            tool_call_response("github_pr_status", serde_json::json!({})),
            plain_response("CANNOT: the manifest is outside my scope."),
        ]);
        let config = AgentConfig {
            max_iterations: 5,
            ..Default::default()
        };
        let registry = scoped_write_registry(workspace.path());
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);
        let context = AgentContext {
            user_prompt: "edit the manifest".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.run_tool_loop(context).await.unwrap();

        assert_eq!(result.denials.len(), 2);
        assert_eq!(result.denials[0].identity, "rust-implementer");
        assert_eq!(result.denials[0].tool, "write_file");
        assert_eq!(result.denials[1].tool, "github_pr_status");
        assert!(!workspace.path().join("Cargo.toml").exists());
        let tool_replies: Vec<&str> = agent
            .conversation_history()
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .map(|m| m.content.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(tool_replies.len(), 2);
        assert!(
            tool_replies[0]
                .contains("Scope denial: identity `rust-implementer` may not call `write_file`"),
            "{}",
            tool_replies[0]
        );
        assert!(
            tool_replies[1].contains("tool is not in scope"),
            "{}",
            tool_replies[1]
        );
        assert_eq!(agent.tool_registry().unwrap().denial_count(), 2);
    }

    struct AlwaysBlocks;

    #[async_trait]
    impl crate::action_auditor::ActionAuditor for AlwaysBlocks {
        fn name(&self) -> &str {
            "always-blocks"
        }

        async fn review_action(
            &self,
            _review: &crate::action_auditor::ActionReview,
            _context: &crate::action_auditor::ActionContext<'_>,
        ) -> Result<crate::action_auditor::ActionVerdict, crate::action_auditor::ActionAuditError>
        {
            Ok(crate::action_auditor::ActionVerdict::block(vec![
                crate::auditor::Reason::new(crate::auditor::ReasonCode::Other, "test block"),
            ]))
        }
    }

    fn gated_registry_for(root: &std::path::Path) -> ToolRegistry {
        let gate = Arc::new(crate::action_auditor::ActionGate::new(
            Arc::new(AlwaysBlocks),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let subject = crate::tools::ActionSubject {
            task_id: crate::task::TaskId("t1".to_string()),
            max_effect: crate::effects::EffectClass::Production,
            window: None,
            repo: "example/repo".to_string(),
            branch: None,
            pr: None,
            environment: None,
            paths: vec![],
            description: String::new(),
        };
        crate::tools::create_tool_registry(root).with_action_gate(gate, subject)
    }

    #[tokio::test]
    async fn test_tool_loop_halts_when_an_action_escalates() {
        let workspace = tempfile::tempdir().unwrap();
        let provider = MockProvider::new(vec![
            tool_call_response("github_pr_status", serde_json::json!({})),
            tool_call_response("github_pr_status", serde_json::json!({})),
            tool_call_response("github_pr_status", serde_json::json!({})),
            plain_response("should never be reached"),
        ]);
        let config = AgentConfig {
            max_iterations: 10,
            ..Default::default()
        };
        let registry = gated_registry_for(workspace.path());
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);
        let context = AgentContext {
            user_prompt: "check pr status repeatedly".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let err = agent.run_tool_loop(context).await.unwrap_err();
        match err {
            AgentError::StateError { message, .. } => {
                assert!(message.contains("escalated"), "{message}");
            }
            other => panic!("expected StateError, got {other:?}"),
        }
        let audit = agent.action_audit();
        assert_eq!(audit.len(), 3);
        let kinds: Vec<_> = audit.iter().map(|entry| entry.verdict.kind()).collect();
        assert_eq!(
            kinds,
            vec![
                crate::auditor::VerdictKind::Block,
                crate::auditor::VerdictKind::Block,
                crate::auditor::VerdictKind::Escalate,
            ],
            "the third denial's logged verdict reflects the escalation upgrade"
        );
        let tool_replies: Vec<&str> = agent
            .conversation_history()
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .map(|m| m.content.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            tool_replies.len(),
            3,
            "the escalating call still gets a tool response"
        );
    }

    #[tokio::test]
    async fn test_state_machine_run_halts_when_an_action_escalates() {
        let workspace = tempfile::tempdir().unwrap();
        let provider = MockProvider::new(wrap_with_state_machine_responses(vec![
            tool_call_response("github_pr_status", serde_json::json!({})),
            tool_call_response("github_pr_status", serde_json::json!({})),
            tool_call_response("github_pr_status", serde_json::json!({})),
        ]));
        let config = AgentConfig {
            max_iterations: 20,
            ..Default::default()
        };
        let registry = gated_registry_for(workspace.path());
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);
        let context = AgentContext {
            user_prompt: "check pr status repeatedly".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let err = agent.run(context).await.unwrap_err();
        match err {
            AgentError::StateError { message, .. } => {
                assert!(message.contains("escalated"), "{message}");
            }
            other => panic!("expected StateError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_state_machine_run_carries_scope_denials() {
        let workspace = tempfile::tempdir().unwrap();
        let provider = MockProvider::new(wrap_with_state_machine_responses(vec![
            tool_call_response(
                "write_file",
                serde_json::json!({"path": "docs/x.md", "content": "x"}),
            ),
            plain_response("CANNOT: docs are outside my scope."),
        ]));
        let config = AgentConfig {
            max_iterations: 20,
            ..Default::default()
        };
        let registry = scoped_write_registry(workspace.path());
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);
        let context = AgentContext {
            user_prompt: "write docs".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.run(context).await.unwrap();
        assert_eq!(result.denials.len(), 1);
        assert_eq!(result.denials[0].tool, "write_file");
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["denials"][0]["reason"]["kind"], "path_outside_scope");
    }

    #[test]
    fn test_agent_loop_with_tools_creation() {
        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let provider = MockProvider::new(vec![]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let agent = AgentLoop::with_tools(config, store, provider, registry);

        assert!(agent.tool_registry().is_some());
        assert!(agent.llm_provider.is_some());
        assert_eq!(agent.state(), &AgentState::EnrichingEntities);
    }

    #[test]
    fn test_agent_loop_backward_compat() {
        let agent = AgentLoop::new(AgentConfig::default());
        assert!(agent.tool_registry().is_none());
        assert!(agent.llm_provider.is_none());

        let store = InMemoryEntityStore::new();
        let agent = AgentLoop::with_entity_store(AgentConfig::default(), store);
        assert!(agent.tool_registry().is_none());
        assert!(agent.llm_provider.is_none());

        let store = InMemoryEntityStore::new();
        let provider: Arc<dyn ModelProvider> = MockProvider::new(vec![]);
        let agent = AgentLoop::with_llm(AgentConfig::default(), store, provider);
        assert!(agent.tool_registry().is_none());
        assert!(agent.llm_provider.is_some());
    }

    #[tokio::test]
    async fn test_perform_entity_modification_with_tools_executes_calls() {
        let provider = MockProvider::new(vec![
            tool_call_response("echo", serde_json::json!({"message": "hello"})),
            plain_response("Done! I echoed the message."),
        ]);

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "Echo hello".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        // Pre-populate conversation history (normally done by run())
        agent
            .conversation_history
            .push(ChatMessage::user("Echo hello"));

        let result = agent
            .perform_entity_modification_with_tools(
                &context,
                &agent.llm_provider.as_ref().unwrap().clone(),
            )
            .await;
        assert!(
            result.is_ok(),
            "perform_entity_modification_with_tools should succeed: {:?}",
            result
        );
        assert_eq!(agent.performed_actions, 1);

        let has_tool_response = agent
            .conversation_history
            .iter()
            .any(|m| m.role == MessageRole::Tool);
        assert!(has_tool_response, "History should contain tool response");
    }

    #[tokio::test]
    async fn test_perform_entity_modification_with_tools_handles_errors() {
        let provider = MockProvider::new(vec![
            tool_call_response("nonexistent_tool", serde_json::json!({})),
            plain_response("I couldn't find that tool."),
        ]);

        let registry = ToolRegistry::new();

        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        // Pre-populate conversation history (normally done by run())
        agent
            .conversation_history
            .push(ChatMessage::user("Do something"));

        let context = AgentContext {
            user_prompt: "Do something".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let provider_clone = agent.llm_provider.as_ref().unwrap().clone();
        let result = agent
            .perform_entity_modification_with_tools(&context, &provider_clone)
            .await;
        assert!(result.is_ok(), "Should handle tool errors gracefully");

        let has_error_response = agent.conversation_history.iter().any(|m| {
            m.role == MessageRole::Tool
                && m.content
                    .as_ref()
                    .map(|c| c.starts_with("Error:"))
                    .unwrap_or(false)
        });
        assert!(has_error_response, "Should have an error tool response");
    }

    #[tokio::test]
    #[allow(deprecated)]
    async fn test_perform_entity_modification_without_tools_mvp_fallback() {
        let config = AgentConfig {
            max_iterations: 10,
            ..Default::default()
        };
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_entity_store(config, store);

        assert!(agent.tool_registry().is_none());

        let context = AgentContext {
            user_prompt: "Create entity".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.perform_entity_modification_mvp(&context).await;
        assert!(result.is_ok());
        assert_eq!(agent.performed_actions, 1);

        let entities = agent
            .entity_store()
            .query(&EntityQuery::default())
            .await
            .unwrap();
        assert_eq!(
            entities.len(),
            1,
            "MVP should create a GitRepository entity"
        );
    }

    #[tokio::test]
    async fn test_perform_entity_modification_with_tools_max_iterations() {
        let responses: Vec<ChatResponse> = (0..40)
            .map(|_| tool_call_response("echo", serde_json::json!({"message": "loop"})))
            .collect();

        let provider = MockProvider::new(responses);

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        // Pre-populate conversation history (normally done by run())
        agent
            .conversation_history
            .push(ChatMessage::user("Keep looping"));

        let context = AgentContext {
            user_prompt: "Keep looping".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let provider_clone = agent.llm_provider.as_ref().unwrap().clone();
        let result = agent
            .perform_entity_modification_with_tools(&context, &provider_clone)
            .await;
        assert!(
            result.is_ok(),
            "Should stop after max iterations without error"
        );
        assert_eq!(agent.performed_actions, 1, "Should count as one action");
        assert_eq!(tool_message_count(&agent), 32);
    }

    fn tool_message_count(agent: &AgentLoop) -> usize {
        agent
            .conversation_history()
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .count()
    }

    #[test]
    fn test_agent_state_transitions() {
        let state = AgentState::EnrichingEntities;
        assert_eq!(state, AgentState::EnrichingEntities);

        let state = AgentState::QueryingEntities;
        assert_eq!(state, AgentState::QueryingEntities);

        let state = AgentState::Completed;
        assert_eq!(state, AgentState::Completed);
    }

    #[test]
    fn test_agent_loop_creation() {
        let config = AgentConfig::default();
        let agent = AgentLoop::new(config);
        assert_eq!(agent.state(), &AgentState::EnrichingEntities);
    }

    #[test]
    fn test_agent_config_default() {
        let config = AgentConfig::default();
        assert_eq!(config.max_iterations, 100);
        assert!(!config.verbose);
        assert_eq!(config.model_name, DEFAULT_MODEL);
    }

    #[tokio::test]
    async fn test_agent_run_completes() {
        let config = AgentConfig {
            max_iterations: 10,
            ..Default::default()
        };
        let mut agent = AgentLoop::new(config);
        let context = AgentContext {
            user_prompt: "test prompt".to_string(),
            conversation_history: vec![],
            app_state_id: "test_state".to_string(),
        };

        let result = agent.run(context).await;
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.task_completed);
    }

    #[tokio::test]
    async fn test_agent_max_iterations() {
        let config = AgentConfig {
            max_iterations: 2,
            ..Default::default()
        };
        let mut agent = AgentLoop::new(config);

        agent.state = AgentState::EnrichingEntities;

        let context = AgentContext {
            user_prompt: "test prompt".to_string(),
            conversation_history: vec![],
            app_state_id: "test_state".to_string(),
        };

        let result = agent.run(context).await;
        assert!(result.is_ok() || matches!(result, Err(AgentError::MaxIterationsExceeded { .. })));
    }

    #[tokio::test]
    async fn test_enriched_error_carries_diagnostics() {
        let responses: Vec<ChatResponse> = (0..5).map(|_| plain_response("not done yet")).collect();
        let provider: Arc<dyn ModelProvider> = MockProvider::new(responses);
        let config = AgentConfig {
            max_iterations: 0,
            ..Default::default()
        };
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);
        let context = AgentContext {
            user_prompt: "Test task".to_string(),
            conversation_history: vec![ChatMessage::user("Test task")],
            app_state_id: "test".to_string(),
        };
        let result = agent.run(context).await;
        assert!(matches!(
            result,
            Err(AgentError::MaxIterationsExceeded { .. })
        ));
        if let Err(e) = result {
            let (tool_calls, conversation, iters, state) = e.diagnostics();
            assert_eq!(iters, 0);
            assert!(matches!(
                state,
                AgentState::EnrichingEntities | AgentState::Completed
            ));
            let _ = tool_calls;
            let _ = conversation;
        }
    }

    /// MVP Test: Agent completes one full control loop modifying entities
    #[tokio::test]
    async fn test_mvp_agent_control_loop_with_entities() {
        let mut entity_store = InMemoryEntityStore::new();

        let initial_repo = Box::new(GitRepository::new(String::new(), "main".to_string()));
        let _initial_id = entity_store.store(initial_repo).await.unwrap();

        assert_eq!(
            entity_store
                .query(&EntityQuery::default())
                .await
                .unwrap()
                .len(),
            1
        );

        let config = AgentConfig {
            max_iterations: 10,
            verbose: true,
            ..Default::default()
        };
        let mut agent = AgentLoop::with_entity_store(config, entity_store);

        let context = AgentContext {
            user_prompt: "Create a new git repository entity".to_string(),
            conversation_history: vec![],
            app_state_id: "mvp_test_state".to_string(),
        };

        let result = agent.run(context).await;

        assert!(result.is_ok(), "Agent should complete successfully");
        let run_result = result.unwrap();
        assert!(
            run_result.task_completed,
            "Task should be marked as completed"
        );
        assert_eq!(run_result.final_state, AgentState::Completed);

        let git_entities = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Git],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            git_entities.len(),
            2,
            "Agent should create exactly one git entity (1 initial + 1 created). Found {}",
            git_entities.len()
        );

        let context_entities = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(context_entities.len(), 1, "Should store one ContextEntity");

        let query = EntityQuery {
            text_query: Some("Git".to_string()),
            ..Default::default()
        };
        let text_results = agent.entity_store().query(&query).await.unwrap();
        assert!(
            !text_results.is_empty(),
            "RAG text search should find entities with 'Git'"
        );

        println!(
            "✅ MVP Test passed: Agent completed control loop with {} git entities",
            git_entities.len()
        );
    }

    #[tokio::test]
    async fn test_agent_with_llm_provider() {
        use model::OllamaProvider;
        let provider = Arc::new(OllamaProvider::with_default_config().unwrap());
        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let agent = AgentLoop::with_llm(config, store, provider);
        assert!(agent.llm_provider.is_some());
    }

    #[tokio::test]
    async fn test_llm_planning() {
        use model::OllamaProvider;

        let provider = match OllamaProvider::with_default_config() {
            Ok(p) => Arc::new(p),
            Err(_) => {
                eprintln!("Skipping LLM planning test: Ollama not available");
                return;
            }
        };

        let config = AgentConfig {
            verbose: true,
            ..Default::default()
        };
        let mut agent = AgentLoop::with_llm(config, InMemoryEntityStore::new(), provider);

        let context = AgentContext {
            user_prompt: "Create a user authentication module".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.plan_entity_modification(&context).await;

        if let Err(ref e) = result {
            let err_msg = e.to_string();
            if err_msg.contains("Ollama") || err_msg.contains("model") || err_msg.contains("LLM") {
                eprintln!("Skipping LLM planning test: Model not available - {}", e);
                return;
            }
        }

        assert!(result.is_ok(), "Planning should succeed: {:?}", result);
        assert!(agent.plan_cache.is_some(), "LLM should create a plan");

        let plan = agent.plan_cache.as_ref().unwrap();
        assert!(plan.len() > 10, "Plan should be non-trivial, got: {}", plan);
    }

    #[tokio::test]
    async fn test_completion_check_fallback_no_llm() {
        let mut agent = AgentLoop::new(AgentConfig::default());

        agent.performed_actions = 1;

        let context = AgentContext {
            user_prompt: "Create git repository".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let is_complete = agent.check_task_completion(&context).await.unwrap();
        assert!(is_complete, "Should be complete when performed_actions > 0");

        agent.performed_actions = 0;
        let is_complete = agent.check_task_completion(&context).await.unwrap();
        assert!(
            !is_complete,
            "Should be incomplete when performed_actions == 0"
        );
    }

    #[tokio::test]
    async fn test_llm_completion_check() {
        use crate::entities::git::types::GitRepository;
        use crate::entities::EntityStore;
        use model::OllamaProvider;

        let provider = match OllamaProvider::with_default_config() {
            Ok(p) => Arc::new(p),
            Err(_) => {
                eprintln!("Skipping LLM completion test: Ollama not available");
                return;
            }
        };

        let mut agent =
            AgentLoop::with_llm(AgentConfig::default(), InMemoryEntityStore::new(), provider);

        agent.performed_actions = 1;
        let repo = Box::new(GitRepository::new(String::new(), "main".to_string()));
        agent.entity_store_mut().store(repo).await.unwrap();

        let context = AgentContext {
            user_prompt: "Create git repository".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.check_task_completion(&context).await;

        if let Err(ref e) = result {
            let err_msg = e.to_string();
            if err_msg.contains("Ollama") || err_msg.contains("model") || err_msg.contains("LLM") {
                eprintln!("Skipping LLM completion test: Model not available - {}", e);
                return;
            }
        }

        let _is_complete = result.unwrap();
    }

    #[tokio::test]
    async fn test_llm_decision_making() {
        use model::OllamaProvider;

        let provider = match OllamaProvider::with_default_config() {
            Ok(p) => Arc::new(p),
            Err(_) => {
                eprintln!("Skipping LLM decision test: Ollama not available");
                return;
            }
        };

        let mut agent =
            AgentLoop::with_llm(AgentConfig::default(), InMemoryEntityStore::new(), provider);

        agent.plan_cache = Some("Create authentication entity".to_string());

        let context = AgentContext {
            user_prompt: "Add user authentication".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.entity_modification_decision(&context).await;

        if result.is_err() {
            eprintln!("Skipping LLM decision test: LLM call failed");
            return;
        }

        let _needs_query = result.unwrap();
    }

    /// Task 8: Full LLM Agent Control Loop Integration Test
    #[tokio::test]
    async fn test_full_llm_agent_control_loop() {
        use crate::entities::git::types::GitRepository;
        use crate::entities::EntityStore;
        use model::OllamaProvider;

        let provider = match OllamaProvider::with_default_config() {
            Ok(p) => Arc::new(p),
            Err(_) => {
                eprintln!("Skipping full LLM test: Ollama not available");
                return;
            }
        };

        let config = AgentConfig {
            max_iterations: 20,
            verbose: true,
            ..Default::default()
        };

        let mut entity_store = InMemoryEntityStore::new();
        let initial = Box::new(GitRepository::new(String::new(), "main".to_string()));
        entity_store.store(initial).await.unwrap();

        let mut agent = AgentLoop::with_llm(config, entity_store, provider);

        let context = AgentContext {
            user_prompt: "Create a new git repository for authentication service".to_string(),
            conversation_history: vec![],
            app_state_id: "llm_test".to_string(),
        };

        let result = agent.run(context).await;

        if result.is_err() {
            eprintln!("Skipping full LLM test: Agent run failed (likely LLM unavailable)");
            return;
        }

        assert!(result.is_ok(), "LLM agent should complete successfully");
        let run_result = result.unwrap();
        assert!(run_result.task_completed);
        assert_eq!(run_result.final_state, AgentState::Completed);

        assert!(agent.plan_cache.is_some(), "LLM should have created a plan");

        println!(
            "✅ LLM Agent Test passed with plan: {:?}",
            agent.plan_cache.as_ref().unwrap()
        );
    }

    /// Task 9: Backward Compatibility Test - MVP Mode Without LLM
    #[tokio::test]
    async fn test_mvp_mode_still_works_without_llm() {
        use crate::entities::git::types::GitRepository;
        use crate::entities::EntityStore;

        let config = AgentConfig {
            max_iterations: 10,
            verbose: true,
            ..Default::default()
        };

        let mut entity_store = InMemoryEntityStore::new();
        let initial = Box::new(GitRepository::new(String::new(), "main".to_string()));
        entity_store.store(initial).await.unwrap();

        let mut agent = AgentLoop::with_entity_store(config, entity_store);

        assert!(
            agent.llm_provider.is_none(),
            "MVP mode should have no LLM provider"
        );

        let context = AgentContext {
            user_prompt: "Create entity".to_string(),
            conversation_history: vec![],
            app_state_id: "mvp".to_string(),
        };

        let result = agent.run(context).await;
        assert!(result.is_ok(), "MVP mode should still work without LLM");

        let run_result = result.unwrap();
        assert!(run_result.task_completed);
        assert_eq!(run_result.final_state, AgentState::Completed);

        assert!(
            agent.plan_cache.is_none(),
            "MVP mode should not populate plan_cache"
        );

        println!("✅ MVP mode backward compatibility verified");
    }

    #[tokio::test]
    #[ignore]
    async fn test_agent_loop_with_ollama_and_tools() {
        use crate::tools::{CalculatorTool, EchoTool};
        use model::OllamaProvider;

        let provider = match OllamaProvider::with_default_config() {
            Ok(p) => Arc::new(p),
            Err(e) => {
                eprintln!("Skipping: Ollama not available: {}", e);
                return;
            }
        };

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        registry.register(Box::new(CalculatorTool::new()));

        let config = AgentConfig {
            max_iterations: 20,
            verbose: true,
            model_name: "qwen3:0.6b".to_string(),
            ..Default::default()
        };

        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "Use the calculate tool to add 5 and 3, then tell me the result."
                .to_string(),
            conversation_history: vec![],
            app_state_id: "integration_test".to_string(),
        };

        let result = agent.run(context).await;
        assert!(result.is_ok(), "Agent run should succeed: {:?}", result);

        let run_result = result.unwrap();
        assert!(run_result.task_completed, "Task should complete");
        assert_eq!(run_result.final_state, AgentState::Completed);

        println!("✅ Agent loop with Ollama and tools completed successfully");
        println!(
            "   Conversation history: {} messages",
            agent.conversation_history.len()
        );
    }

    #[tokio::test]
    async fn test_state_machine_run_stores_context_entity() {
        let config = AgentConfig {
            max_iterations: 10,
            ..Default::default()
        };
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_entity_store(config, store);

        let context = AgentContext {
            user_prompt: "store entity test".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.run(context).await;
        assert!(result.is_ok());

        let all_context = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            all_context.len(),
            1,
            "Should store exactly one ContextEntity"
        );
        assert_eq!(
            all_context[0].entity_type,
            crate::entities::EntityType::Context
        );

        let by_prompt = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                text_query: Some("store entity test".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(by_prompt.len(), 1, "Entity should contain task_description");

        let by_model = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                text_query: Some(DEFAULT_MODEL.to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(by_model.len(), 1, "Entity should contain model_used");
    }

    #[tokio::test]
    async fn test_tool_loop_run_stores_context_entity() {
        let provider = MockProvider::new(wrap_with_state_machine_responses(vec![plain_response(
            "Task complete!",
        )]));

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig {
            max_iterations: 20,
            ..Default::default()
        };
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "do something".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.run(context).await;
        assert!(result.is_ok(), "Agent run should succeed: {:?}", result);

        let all_context = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            all_context.len(),
            1,
            "Should store exactly one ContextEntity"
        );

        let by_prompt = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                text_query: Some("do something".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            !by_prompt.is_empty(),
            "Entity should contain task_description"
        );

        let by_model = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                text_query: Some(DEFAULT_MODEL.to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!by_model.is_empty(), "Entity should contain model_used");

        let by_summary = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                text_query: Some("Task complete!".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            !by_summary.is_empty(),
            "Entity should contain result_summary"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_stores_tool_calls_made() {
        let provider = MockProvider::new(wrap_with_state_machine_responses(vec![
            tool_call_response("echo", serde_json::json!({"message": "ping"})),
            plain_response("All done."),
        ]));

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig {
            max_iterations: 20,
            ..Default::default()
        };
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "echo ping".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        agent.run(context).await.unwrap();

        let by_tool_name = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                text_query: Some("echo".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            !by_tool_name.is_empty(),
            "Entity should contain tool call name"
        );

        let by_summary = agent
            .entity_store()
            .query(&EntityQuery {
                entity_types: vec![crate::entities::EntityType::Context],
                text_query: Some("All done.".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            !by_summary.is_empty(),
            "Entity should contain result_summary"
        );
    }

    fn assistant_tool_calls(calls: Vec<(&str, &str, serde_json::Value)>) -> ChatMessage {
        ChatMessage {
            role: MessageRole::Assistant,
            content: None,
            tool_calls: Some(
                calls
                    .into_iter()
                    .map(|(id, name, args)| ToolCall {
                        id: id.to_string(),
                        function: FunctionCall {
                            name: name.to_string(),
                            arguments: args,
                        },
                    })
                    .collect(),
            ),
            tool_call_id: None,
        }
    }

    /// `extract_tool_calls_from_history` pairs each assistant tool call with
    /// its matching `MessageRole::Tool` response by `tool_call_id`, even when
    /// the response arrives several messages later or interleaved with other
    /// assistant turns.
    #[test]
    fn extract_tool_calls_pairs_calls_with_their_responses() {
        let history = vec![
            ChatMessage::user("do two things"),
            assistant_tool_calls(vec![
                ("call_a", "echo", serde_json::json!({"msg": "hello"})),
                ("call_b", "calc", serde_json::json!({"x": 2})),
            ]),
            ChatMessage::tool_response("call_b", "4"),
            ChatMessage::tool_response("call_a", "hello"),
            ChatMessage::assistant("done"),
        ];

        let mut records = extract_tool_calls_from_history(&history, None);
        records.sort_by(|a, b| a.call_id.cmp(&b.call_id));

        assert_eq!(records.len(), 2);
        assert_eq!(records[0].call_id, "call_a");
        assert_eq!(records[0].tool_name, "echo");
        assert_eq!(records[0].result, "hello");
        assert_eq!(records[1].call_id, "call_b");
        assert_eq!(records[1].tool_name, "calc");
        assert_eq!(records[1].result, "4");
    }

    #[test]
    fn extract_tool_calls_keeps_calls_that_reuse_an_id_across_turns() {
        let history = vec![
            ChatMessage::user("edit twice"),
            assistant_tool_calls(vec![(
                "call_0",
                "read_file",
                serde_json::json!({"path": "a"}),
            )]),
            ChatMessage::tool_response("call_0", "first result"),
            assistant_tool_calls(vec![(
                "call_0",
                "write_file",
                serde_json::json!({"path": "b"}),
            )]),
            ChatMessage::tool_response("call_0", "second result"),
            assistant_tool_calls(vec![("call_0", "cargo_check", serde_json::json!({}))]),
        ];

        let records = extract_tool_calls_from_history(&history, None);

        assert_eq!(records.len(), 3);
        assert_eq!(records[0].tool_name, "read_file");
        assert_eq!(records[0].result, "first result");
        assert_eq!(records[1].tool_name, "write_file");
        assert_eq!(records[1].result, "second result");
        assert_eq!(records[2].tool_name, "cargo_check");
        assert_eq!(records[2].result, "");
    }

    /// A tool call without a matching response (model crashed or response
    /// truncated) yields a record with an empty `result` rather than dropping
    /// the call. This preserves the diagnostic trail when surfacing errors.
    #[test]
    fn extract_tool_calls_keeps_unanswered_calls_with_empty_result() {
        let history = vec![
            assistant_tool_calls(vec![("orphan", "search", serde_json::json!({"q": "x"}))]),
            // No tool response for "orphan".
        ];

        let records = extract_tool_calls_from_history(&history, None);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].call_id, "orphan");
        assert_eq!(records[0].result, "");
    }

    /// Tool responses whose `tool_call_id` was never emitted by an assistant
    /// turn are ignored — we only ever surface records that originated from a
    /// real tool call.
    #[test]
    fn extract_tool_calls_ignores_orphan_tool_responses() {
        let history = vec![
            ChatMessage::user("hi"),
            ChatMessage::tool_response("never_called", "stale"),
            ChatMessage::assistant("ok"),
        ];

        assert!(extract_tool_calls_from_history(&history, None).is_empty());
    }

    /// With a registry attached, each record carries the effect class the
    /// tool declares; calls to unregistered tools (which never executed)
    /// carry no attribution at all.
    #[test]
    fn extract_tool_calls_attributes_effects_from_registry() {
        use crate::effects::EffectClass;
        use crate::tools::{CalculatorTool, WriteFileTool};

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(CalculatorTool::new()));
        registry.register(Box::new(WriteFileTool::new(std::path::PathBuf::from("."))));
        let history = vec![
            assistant_tool_calls(vec![
                ("call_a", "calculate", serde_json::json!({"x": 2})),
                ("call_b", "write_file", serde_json::json!({"path": "f"})),
                ("call_c", "unregistered", serde_json::json!({})),
            ]),
            ChatMessage::tool_response("call_a", "4"),
        ];

        let mut records = extract_tool_calls_from_history(&history, Some(&registry));
        records.sort_by(|a, b| a.call_id.cmp(&b.call_id));

        assert_eq!(
            records[0].effect,
            Some(EffectRecord::new(EffectClass::None))
        );
        assert_eq!(
            records[1].effect,
            Some(EffectRecord::new(EffectClass::Workspace))
        );
        assert_eq!(records[2].effect, None);

        let without_registry = extract_tool_calls_from_history(&history, None);
        assert!(without_registry.iter().all(|r| r.effect.is_none()));
    }

    /// `extract_result_summary` returns the most recent assistant message
    /// whose `tool_calls` is `None`. Assistant turns that emit tool calls are
    /// transient orchestration steps and must not be treated as the final
    /// answer.
    #[test]
    fn extract_result_summary_skips_assistant_messages_with_tool_calls() {
        let history = vec![
            ChatMessage::user("ask"),
            assistant_tool_calls(vec![("c1", "search", serde_json::json!({}))]),
            ChatMessage::tool_response("c1", "42"),
            ChatMessage::assistant("the answer is 42"),
        ];

        assert_eq!(extract_result_summary(&history), "the answer is 42");
    }

    /// With no plain assistant message at all, the summary is empty rather
    /// than panicking or returning the latest tool-calling assistant turn.
    #[test]
    fn extract_result_summary_empty_when_no_plain_assistant_turn() {
        let history = vec![
            ChatMessage::user("ask"),
            assistant_tool_calls(vec![("c1", "noop", serde_json::json!({}))]),
        ];
        assert_eq!(extract_result_summary(&history), "");
    }

    /// Regression guard for the `with_llm` / `with_tools` constructors that
    /// chain through `with_entity_store` via struct update syntax. All four
    /// entry points must produce an agent in `EnrichingEntities`, with zero
    /// counters, an empty conversation, and no plan cache, regardless of
    /// which LLM/tool dependencies are wired in.
    #[test]
    fn all_constructors_initialize_to_a_clean_enriching_state() {
        let configs = [AgentConfig::default(), AgentConfig::default()];
        let providers: Vec<Arc<dyn ModelProvider>> = vec![MockProvider::new(vec![])];

        let agents: Vec<Box<dyn std::any::Any>> = vec![
            Box::new(AgentLoop::new(configs[0].clone())),
            Box::new(AgentLoop::with_entity_store(
                configs[1].clone(),
                InMemoryEntityStore::new(),
            )),
            Box::new(AgentLoop::with_llm(
                AgentConfig::default(),
                InMemoryEntityStore::new(),
                providers[0].clone(),
            )),
            Box::new(AgentLoop::with_tools(
                AgentConfig::default(),
                InMemoryEntityStore::new(),
                providers[0].clone(),
                ToolRegistry::new(),
            )),
        ];

        for boxed in agents {
            // Each agent has the default in-memory store concrete type.
            let agent: &AgentLoop<InMemoryEntityStore> = boxed.downcast_ref().unwrap();
            assert_eq!(agent.state(), &AgentState::EnrichingEntities);
            assert_eq!(agent.iterations, 0);
            assert_eq!(agent.performed_actions, 0);
            assert!(agent.plan_cache.is_none());
            assert!(agent.conversation_history.is_empty());
            assert!(agent.state_history().is_empty());
        }
    }

    #[tokio::test]
    async fn test_tool_loop_single_stop_counts_one_iteration() {
        let provider = MockProvider::new(vec![plain_response("Done")]);

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "test".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.run_tool_loop(context).await.unwrap();
        assert_eq!(
            result.iterations, 1,
            "Stop on first call should count as 1 iteration"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_tool_call_then_stop_counts_two_iterations() {
        let provider = MockProvider::new(vec![
            tool_call_response("echo", serde_json::json!({"message": "hello"})),
            plain_response("All done."),
        ]);

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "echo hello".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.run_tool_loop(context).await.unwrap();
        assert_eq!(
            result.iterations, 2,
            "One tool call then stop should count as 2 iterations"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_accumulates_token_usage() {
        let provider = MockProvider::new(vec![
            ChatResponse {
                usage: Some(Usage {
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    total_tokens: 150,
                }),
                ..tool_call_response("echo", serde_json::json!({"message": "hi"}))
            },
            ChatResponse {
                usage: Some(Usage {
                    prompt_tokens: 200,
                    completion_tokens: 80,
                    total_tokens: 280,
                }),
                ..plain_response("Done")
            },
        ]);

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "test usage".to_string(),
            conversation_history: vec![],
            app_state_id: "test".to_string(),
        };

        let result = agent.run_tool_loop(context).await.unwrap();
        let usage = result
            .token_usage
            .expect("tool loop should return Some(usage)");
        assert_eq!(usage.prompt_tokens, 300);
        assert_eq!(usage.completion_tokens, 130);
        assert_eq!(usage.total_tokens, 430);
    }

    #[test]
    fn test_set_tool_registry_attaches_registry() {
        let mut agent = AgentLoop::new(AgentConfig::default());
        assert!(agent.tool_registry().is_none());

        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        agent.set_tool_registry(registry);

        assert!(agent.tool_registry().is_some());
    }

    #[tokio::test]
    async fn test_tool_loop_errors_when_no_provider_configured() {
        let mut agent = AgentLoop::new(AgentConfig::default());
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        agent.set_tool_registry(registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let err = agent
            .run_tool_loop(context)
            .await
            .expect_err("no provider should produce an error");
        let msg = format!("{err}");
        assert!(
            msg.contains("No provider configured"),
            "expected provider-missing diagnostic, got: {msg}"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_propagates_llm_call_failure() {
        let provider = MockProvider::new(vec![]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let agent_config = AgentConfig::default();
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(agent_config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let err = agent
            .run_tool_loop(context)
            .await
            .expect_err("empty mock should error on chat()");
        let msg = format!("{err}");
        assert!(
            msg.contains("LLM call failed"),
            "expected LLM-call-failed diagnostic, got: {msg}"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_errors_on_empty_choices() {
        let empty_choices = ChatResponse {
            choices: vec![],
            usage: None,
        };
        let provider = MockProvider::new(vec![empty_choices]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(AgentConfig::default(), store, provider, registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let err = agent
            .run_tool_loop(context)
            .await
            .expect_err("empty choices should error");
        let msg = format!("{err}");
        assert!(
            msg.contains("Empty response from model"),
            "expected empty-response diagnostic, got: {msg}"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_max_iterations_exceeded() {
        let provider = MockProvider::new(vec![tool_call_response(
            "echo",
            serde_json::json!({"message": "loop forever"}),
        )]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig {
            max_iterations: 0,
            ..Default::default()
        };
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "loop".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let err = agent
            .run_tool_loop(context)
            .await
            .expect_err("max_iterations=0 must trip the cap immediately");
        assert!(matches!(err, AgentError::MaxIterationsExceeded { .. }));
    }

    #[tokio::test]
    async fn test_tool_loop_seeds_system_prompt_and_history() {
        let provider = MockProvider::new(vec![plain_response("ack")]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));

        let config = AgentConfig {
            system_prompt: "you are a Rust assistant".to_string(),
            ..Default::default()
        };
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(config, store, provider, registry);

        let context = AgentContext {
            user_prompt: "ignored".to_string(),
            conversation_history: vec![ChatMessage::user("seed message")],
            app_state_id: "t".to_string(),
        };

        agent.run_tool_loop(context).await.unwrap();

        let history = &agent.conversation_history;
        let has_system = history.iter().any(|m| {
            matches!(m.role, MessageRole::System)
                && matches!(m.content.as_deref(), Some(c) if c.contains("Rust assistant"))
        });
        let has_seed = history.iter().any(|m| {
            matches!(m.role, MessageRole::User)
                && matches!(m.content.as_deref(), Some(c) if c.contains("seed message"))
        });

        assert!(has_system, "system prompt should be seeded into history");
        assert!(has_seed, "context conversation_history should be appended");
    }

    #[tokio::test]
    async fn test_tool_loop_increments_progress_counter() {
        use std::sync::atomic::AtomicUsize;
        let provider = MockProvider::new(vec![
            tool_call_response("echo", serde_json::json!({"message": "hi"})),
            plain_response("done"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(AgentConfig::default(), store, provider, registry);
        let counter = Arc::new(AtomicUsize::new(0));
        agent.set_progress_counter(counter.clone());

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        agent.run_tool_loop(context).await.unwrap();
        assert_eq!(
            counter.load(Ordering::Relaxed),
            2,
            "progress counter should track each LLM round-trip"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_formats_tool_execution_error_into_response() {
        let provider = MockProvider::new(vec![
            tool_call_response("nonexistent_tool", serde_json::json!({})),
            plain_response("done"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(AgentConfig::default(), store, provider, registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let result = agent.run_tool_loop(context).await.unwrap();
        let saw_error_response = agent.conversation_history.iter().any(|m| {
            matches!(m.role, MessageRole::Tool)
                && matches!(m.content.as_deref(), Some(c) if c.starts_with("Error:"))
        });
        assert!(
            saw_error_response,
            "registry execute Err must be formatted as a tool response"
        );
        assert!(result.task_completed);
    }

    #[tokio::test]
    async fn test_tool_loop_tolerates_entity_store_failure() {
        use crate::entities::{
            Entity, EntityError, EntityId, EntityRelationship, EntityResult, EntityType,
            QueryResult, RelationshipType,
        };

        struct FailingStore;
        #[async_trait]
        impl EntityStore for FailingStore {
            async fn store(&mut self, _entity: Box<dyn Entity>) -> EntityResult<EntityId> {
                Err(EntityError::StorageError("simulated".to_string()))
            }
            async fn exists(&self, _id: &str) -> bool {
                false
            }
            async fn update(&mut self, _entity: Box<dyn Entity>) -> EntityResult<()> {
                Ok(())
            }
            async fn delete(&mut self, _id: &str) -> EntityResult<()> {
                Ok(())
            }
            async fn query(&self, _query: &EntityQuery) -> EntityResult<Vec<QueryResult>> {
                Ok(vec![])
            }
            async fn get_relationships(&self, _id: &str) -> EntityResult<Vec<EntityRelationship>> {
                Ok(vec![])
            }
            async fn create_relationship(
                &mut self,
                _relationship: EntityRelationship,
            ) -> EntityResult<()> {
                Ok(())
            }
            async fn delete_relationship(
                &mut self,
                _from: &str,
                _to: &str,
                _relationship_type: RelationshipType,
            ) -> EntityResult<()> {
                Ok(())
            }
            async fn list_by_kind(&self, _kind: EntityType) -> EntityResult<Vec<EntityId>> {
                Ok(vec![])
            }
        }

        let provider = MockProvider::new(vec![plain_response("done")]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let mut agent =
            AgentLoop::with_tools(AgentConfig::default(), FailingStore, provider, registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let result = agent
            .run_tool_loop(context)
            .await
            .expect("entity store failure must be tolerated, not propagated");
        assert!(result.task_completed);
    }

    #[tokio::test]
    async fn test_tool_loop_errors_on_unexpected_finish_reason() {
        let response = ChatResponse {
            choices: vec![Choice {
                message: ChatMessage {
                    role: MessageRole::Assistant,
                    content: Some("trimmed".to_string()),
                    tool_calls: None,
                    tool_call_id: None,
                },
                finish_reason: Some(FinishReason::Length),
            }],
            usage: None,
        };
        let provider = MockProvider::new(vec![response]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(AgentConfig::default(), store, provider, registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let err = agent
            .run_tool_loop(context)
            .await
            .expect_err("unexpected finish_reason must error");
        let msg = format!("{err}");
        assert!(
            msg.contains("Unexpected finish reason"),
            "expected unexpected-finish-reason diagnostic, got: {msg}"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_treats_no_finish_reason_as_stop() {
        let response_with_none_finish = ChatResponse {
            choices: vec![Choice {
                message: ChatMessage {
                    role: MessageRole::Assistant,
                    content: Some("done".to_string()),
                    tool_calls: None,
                    tool_call_id: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let provider = MockProvider::new(vec![response_with_none_finish]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(AgentConfig::default(), store, provider, registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let result = agent.run_tool_loop(context).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(result.final_state, AgentState::Completed);
    }

    #[tokio::test]
    async fn test_tool_loop_handles_tool_calls_finish_with_no_calls() {
        let provider = MockProvider::new(vec![
            ChatResponse {
                choices: vec![Choice {
                    message: ChatMessage {
                        role: MessageRole::Assistant,
                        content: None,
                        tool_calls: None,
                        tool_call_id: None,
                    },
                    finish_reason: Some(FinishReason::ToolCalls),
                }],
                usage: None,
            },
            plain_response("done"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        let store = InMemoryEntityStore::new();
        let mut agent = AgentLoop::with_tools(AgentConfig::default(), store, provider, registry);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let result = agent.run_tool_loop(context).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(
            result.iterations, 2,
            "ToolCalls finish with no calls should still advance an iteration"
        );
    }

    #[tokio::test]
    async fn test_tool_loop_errors_when_tool_call_without_registry() {
        let provider = MockProvider::new(vec![tool_call_response(
            "echo",
            serde_json::json!({"message": "x"}),
        )]);
        let mut agent = AgentLoop::new(AgentConfig::default());
        agent.llm_provider = Some(provider);

        let context = AgentContext {
            user_prompt: "x".to_string(),
            conversation_history: vec![],
            app_state_id: "t".to_string(),
        };

        let err = agent
            .run_tool_loop(context)
            .await
            .expect_err("tool_calls finish reason without registry must error");
        let msg = format!("{err}");
        assert!(
            msg.contains("No tool registry"),
            "expected no-tool-registry diagnostic, got: {msg}"
        );
    }

    fn write_capable_registry(root: &std::path::Path) -> ToolRegistry {
        let mut identity = crate::identity::example();
        identity.scope.max_effect = crate::effects::EffectClass::Workspace;
        identity.scope.paths = vec!["**".to_string()];
        identity.scope.tools = ["write_file", "read_file", "search", "list_directory"]
            .iter()
            .map(|t| t.parse().unwrap())
            .collect();
        crate::tools::create_tool_registry_for(root, &identity).unwrap()
    }

    fn read_only_registry(root: &std::path::Path) -> ToolRegistry {
        crate::tools::create_tool_registry(root).read_only_unscoped()
    }

    fn nudge_messages(agent: &AgentLoop) -> Vec<String> {
        agent
            .conversation_history()
            .iter()
            .filter(|m| m.role == MessageRole::User)
            .filter_map(|m| m.content.clone())
            .filter(|c| c.contains("CANNOT:"))
            .collect()
    }

    fn progress_context() -> AgentContext {
        AgentContext {
            user_prompt: "add a unit test".to_string(),
            conversation_history: vec![ChatMessage::user("add a unit test")],
            app_state_id: "np".to_string(),
        }
    }

    fn progress_agent(
        responses: Vec<ChatResponse>,
        registry: ToolRegistry,
        nudges: usize,
    ) -> AgentLoop {
        let config = AgentConfig {
            max_iterations: 20,
            max_no_progress_nudges: nudges,
            ..Default::default()
        };
        AgentLoop::with_tools(
            config,
            InMemoryEntityStore::new(),
            MockProvider::new(responses),
            registry,
        )
    }

    fn write_call() -> ChatResponse {
        tool_call_response(
            "write_file",
            serde_json::json!({"path": "t.txt", "content": "work"}),
        )
    }

    #[test]
    fn default_allows_two_no_progress_nudges() {
        assert_eq!(AgentConfig::default().max_no_progress_nudges, 2);
    }

    #[tokio::test]
    async fn tool_loop_nudges_a_write_capable_agent_that_only_announces_then_accepts_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![
                plain_response("I will add a unit test."),
                write_call(),
                plain_response("done"),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(result.result_summary, "done");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("t.txt")).unwrap(),
            "work"
        );
        let nudges = nudge_messages(&agent);
        assert_eq!(nudges.len(), 1);
        assert!(nudges[0].contains("write_file"), "{}", nudges[0]);
        assert!(nudges[0].contains("read_file"), "{}", nudges[0]);
    }

    fn edit_call() -> ChatResponse {
        tool_call_response(
            "edit_file",
            serde_json::json!({"path": "t.txt", "old_string": "alpha", "new_string": "beta"}),
        )
    }

    #[tokio::test]
    async fn tool_loop_counts_an_edit_file_call_as_progress() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let mut agent = progress_agent(
            vec![edit_call(), plain_response("done")],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(result.result_summary, "done");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("t.txt")).unwrap(),
            "beta\n"
        );
        assert!(nudge_messages(&agent).is_empty());
    }

    fn insert_registry(root: &std::path::Path) -> ToolRegistry {
        let mut identity = crate::identity::example();
        identity.scope.max_effect = crate::effects::EffectClass::Workspace;
        identity.scope.paths = vec!["**".to_string()];
        identity.scope.tools = ["insert_line", "write_file", "read_file"]
            .iter()
            .map(|t| t.parse().unwrap())
            .collect();
        crate::tools::create_tool_registry_for(root, &identity).unwrap()
    }

    fn insert_call(line: u64) -> ChatResponse {
        tool_call_response(
            "insert_line",
            serde_json::json!({"path": "t.txt", "line": line, "content": "beta"}),
        )
    }

    #[tokio::test]
    async fn an_insert_line_pass_is_progress_and_completes_the_task() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let responses = planned(vec![vec![insert_call(1), plain_response("done")]]);
        let mut agent = progress_agent(responses, insert_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert_eq!(result.result_summary, "done");
        assert!(nudge_messages(&agent).is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("t.txt")).unwrap(),
            "beta\nalpha\n"
        );
    }

    #[tokio::test]
    async fn an_insert_line_resets_the_turn_count() {
        let dir = cutoff_dir();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let responses = planned(vec![
            reads(20),
            vec![insert_call(1)],
            reads(20),
            vec![plain_response("done")],
        ]);
        let mut agent = progress_agent(responses, insert_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert_eq!(result.tool_calls_made.len(), 41);
    }

    #[tokio::test]
    async fn a_failed_insert_line_is_counted_and_the_nudge_names_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let mut agent = progress_agent(
            vec![
                insert_call(9),
                plain_response("Soon."),
                plain_response("Soon."),
            ],
            insert_registry(dir.path()),
            1,
        );
        let err = agent.run_tool_loop(progress_context()).await.unwrap_err();
        let (detail, _) = no_progress(&err);
        assert_eq!(detail.failed_edits, 1);
        let nudges = nudge_messages(&agent);
        assert!(
            nudges[0].contains("To change files use: edit_file, insert_line, write_file."),
            "{}",
            nudges[0]
        );
    }

    #[tokio::test]
    async fn tool_loop_nudge_names_edit_file_before_write_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![plain_response("I will fix it."), plain_response("still no")],
            write_capable_registry(dir.path()),
            1,
        );
        agent.run_tool_loop(progress_context()).await.unwrap_err();
        let nudges = nudge_messages(&agent);
        assert_eq!(nudges.len(), 1);
        let edit = nudges[0].find("edit_file").expect(&nudges[0]);
        let write = nudges[0].find("write_file").expect(&nudges[0]);
        assert!(edit < write, "{}", nudges[0]);
    }

    #[tokio::test]
    async fn tool_loop_does_not_nudge_for_edit_file_when_the_card_lacks_write_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut identity = crate::identity::example();
        identity.scope.max_effect = crate::effects::EffectClass::Workspace;
        identity.scope.paths = vec!["**".to_string()];
        identity.scope.tools = vec!["read_file".parse().unwrap()];
        let registry = crate::tools::create_tool_registry_for(dir.path(), &identity).unwrap();
        assert!(registry.get_tool("edit_file").is_none());
        let mut agent = progress_agent(vec![plain_response("Looks fine.")], registry, 2);
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn tool_loop_fails_with_no_progress_after_exactly_the_configured_nudges() {
        let dir = tempfile::tempdir().unwrap();
        let long = "I will do it. ".repeat(200);
        let mut agent = progress_agent(
            vec![
                plain_response("first"),
                plain_response("second"),
                plain_response(&long),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let err = agent.run_tool_loop(progress_context()).await.unwrap_err();
        assert_eq!(nudge_messages(&agent).len(), 2);
        match &err {
            AgentError::NoProgress {
                nudges,
                last_message,
                conversation_snapshot,
                ..
            } => {
                assert_eq!(*nudges, 2);
                assert!(
                    last_message.chars().count() <= 500,
                    "{}",
                    last_message.len()
                );
                assert!(last_message.starts_with("I will do it."));
                assert!(!conversation_snapshot.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert!(err.to_string().chars().count() < 800);
    }

    #[tokio::test]
    async fn tool_loop_zero_nudges_fails_at_the_first_empty_stop() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![plain_response("I will do it")],
            write_capable_registry(dir.path()),
            0,
        );
        let err = agent.run_tool_loop(progress_context()).await.unwrap_err();
        assert!(
            matches!(err, AgentError::NoProgress { nudges: 0, .. }),
            "{err:?}"
        );
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn tool_loop_accepts_a_cannot_answer_without_nudging() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![plain_response("  cannot: the file does not exist.")],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(result.result_summary, "  cannot: the file does not exist.");
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn tool_loop_does_not_guard_a_read_only_registry() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![plain_response("Looks fine to me.")],
            read_only_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn tool_loop_accepts_the_first_stop_after_a_write_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![write_call(), plain_response("done")],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn tool_loop_a_read_only_tool_call_does_not_count_as_progress() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let mut agent = progress_agent(
            vec![
                tool_call_response("read_file", serde_json::json!({"path": "a.txt"})),
                plain_response("I will add a test"),
                write_call(),
                plain_response("done"),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(nudge_messages(&agent).len(), 1);
    }

    #[tokio::test]
    async fn state_machine_nudges_a_write_capable_agent_that_only_announces() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            wrap_with_state_machine_responses(vec![
                plain_response("I will add a unit test."),
                write_call(),
                plain_response("done"),
            ]),
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("t.txt")).unwrap(),
            "work"
        );
        let nudges = nudge_messages(&agent);
        assert_eq!(nudges.len(), 1);
        assert!(nudges[0].contains("write_file"), "{}", nudges[0]);
    }

    #[tokio::test]
    async fn state_machine_fails_with_no_progress_after_exactly_the_configured_nudges() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            wrap_with_state_machine_responses(vec![
                plain_response("one"),
                plain_response("two"),
                plain_response("three"),
            ]),
            write_capable_registry(dir.path()),
            2,
        );
        let err = agent.run(progress_context()).await.unwrap_err();
        assert_eq!(nudge_messages(&agent).len(), 2);
        match &err {
            AgentError::NoProgress {
                nudges,
                last_message,
                conversation_snapshot,
                ..
            } => {
                assert_eq!(*nudges, 2);
                assert_eq!(last_message, "three");
                assert!(!conversation_snapshot.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn state_machine_accepts_a_cannot_answer_as_completion_without_nudging() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![
                plain_response("Plan: execute the task"),
                plain_response("CANNOT: the target file does not exist."),
                plain_response("INCOMPLETE"),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(
            result.result_summary,
            "CANNOT: the target file does not exist."
        );
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn state_machine_does_not_guard_a_read_only_registry() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            wrap_with_state_machine_responses(vec![plain_response("Looks fine.")]),
            read_only_registry(dir.path()),
            2,
        );
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn state_machine_accepts_the_first_stop_after_a_write_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            wrap_with_state_machine_responses(vec![write_call(), plain_response("done")]),
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    async fn tool_messages_after_a_large_read(state_machine: bool) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.txt"), "row\n".repeat(5_000)).unwrap();
        let read = tool_call_response("read_file", serde_json::json!({"path": "big.txt"}));
        let calls = vec![read, plain_response("Looks fine.")];
        let responses = if state_machine {
            wrap_with_state_machine_responses(calls)
        } else {
            calls
        };
        let mut agent = progress_agent(responses, read_only_registry(dir.path()), 2);
        let result = if state_machine {
            agent.run(progress_context()).await
        } else {
            agent.run_tool_loop(progress_context()).await
        };
        assert!(result.is_ok(), "{result:?}");
        agent
            .conversation_history
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .filter_map(|m| m.content.clone())
            .collect()
    }

    #[tokio::test]
    async fn both_dispatch_paths_bound_tool_results() {
        for state_machine in [false, true] {
            let messages = tool_messages_after_a_large_read(state_machine).await;
            assert_eq!(messages.len(), 1);
            assert!(
                messages[0].contains("call read_file with start_line=201"),
                "state_machine={state_machine}: {} chars",
                messages[0].len()
            );
        }
    }

    struct FirstRequest(Mutex<Option<ChatRequest>>);

    #[async_trait]
    impl ModelProvider for FirstRequest {
        async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
            self.0.lock().unwrap().get_or_insert(request);
            Ok(plain_response("COMPLETE"))
        }

        async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn health_check(&self) -> ModelResult<()> {
            Ok(())
        }

        fn provider_name(&self) -> &'static str {
            "first-request"
        }
    }

    #[tokio::test]
    async fn the_planning_request_names_the_registered_tools() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(FirstRequest(Mutex::new(None)));
        let mut agent = AgentLoop::with_tools(
            AgentConfig::default(),
            InMemoryEntityStore::new(),
            provider.clone(),
            crate::tools::create_tool_registry(dir.path()),
        );
        agent
            .plan_entity_modification(&progress_context())
            .await
            .unwrap();
        let request = provider.0.lock().unwrap().take().unwrap();
        let prompt = request.messages[0].content.clone().unwrap();
        assert!(
            prompt.contains("FILE EDIT TOOLS: edit_file, insert_line, write_file\n"),
            "{prompt}"
        );
        assert!(
            prompt.contains(
                "READ TOOLS: calculate, echo, git_diff, git_status, list_directory, read_file, search\n"
            ),
            "{prompt}"
        );
        let others = prompt
            .lines()
            .find(|line| line.starts_with("OTHER TOOLS: "))
            .unwrap();
        assert!(others.contains("github_pr_status"), "{others}");
        assert!(!others.contains("write_file"), "{others}");
        assert!(prompt.ends_with("Use only these tool names."), "{prompt}");
        assert!(!prompt.contains("file_write"), "{prompt}");
    }

    fn repo_tool_only_registry(root: &std::path::Path) -> ToolRegistry {
        let mut identity = crate::identity::example();
        identity.scope.max_effect = crate::effects::EffectClass::Repository;
        identity.scope.tools = vec![
            "read_file".parse().unwrap(),
            "github_pr_status".parse().unwrap(),
        ];
        crate::tools::create_tool_registry_for(root, &identity).unwrap()
    }

    #[tokio::test]
    async fn tool_loop_does_not_guard_an_agent_without_a_file_editing_tool() {
        let dir = tempfile::tempdir().unwrap();
        let registry = repo_tool_only_registry(dir.path());
        assert!(registry.get_tool("github_pr_status").is_some());
        assert!(registry.get_tool("write_file").is_none());
        let mut agent = progress_agent(vec![plain_response("Looks fine.")], registry, 2);
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    fn windowed_agent(dir: &std::path::Path, window_secs: u64) -> AgentLoop {
        let mut agent = progress_agent(vec![], write_capable_registry(dir), 2);
        agent.config.max_inactivity = Some(std::time::Duration::from_secs(window_secs));
        agent.reset_progress();
        agent
    }

    #[tokio::test(start_paused = true)]
    async fn inactivity_window_nudges_past_the_stop_count_while_it_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = windowed_agent(dir.path(), 2700);
        for _ in 0..5 {
            assert!(matches!(
                agent.judge_stop("I will do it."),
                StopVerdict::Nudge
            ));
            tokio::time::advance(std::time::Duration::from_secs(60)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn inactivity_window_gives_up_once_it_has_elapsed_without_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = windowed_agent(dir.path(), 2700);
        assert!(matches!(agent.judge_stop("Working."), StopVerdict::Nudge));
        tokio::time::advance(std::time::Duration::from_secs(2701)).await;
        assert!(matches!(
            agent.judge_stop("Still working."),
            StopVerdict::GiveUp
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_successful_edit_restarts_the_inactivity_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = windowed_agent(dir.path(), 2700);
        tokio::time::advance(std::time::Duration::from_secs(2000)).await;
        agent.note_tool_call("write_file", true);
        tokio::time::advance(std::time::Duration::from_secs(2000)).await;
        assert!(!agent.is_guarded());
        let mut unedited = windowed_agent(dir.path(), 2700);
        tokio::time::advance(std::time::Duration::from_secs(2000)).await;
        unedited.note_tool_call("write_file", false);
        tokio::time::advance(std::time::Duration::from_secs(2000)).await;
        assert!(matches!(unedited.judge_stop("Done."), StopVerdict::GiveUp));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_accepted_inside_the_inactivity_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = windowed_agent(dir.path(), 2700);
        assert!(matches!(
            agent.judge_stop("CANNOT: the file does not exist."),
            StopVerdict::Accept
        ));
    }

    #[test]
    fn inactivity_window_defaults_to_forty_five_minutes_and_zero_disables() {
        assert_eq!(
            inactivity_window_from(None),
            Ok(Some(std::time::Duration::from_secs(2700)))
        );
        assert_eq!(inactivity_window_from(Some("0")), Ok(None));
        assert_eq!(
            inactivity_window_from(Some("600")),
            Ok(Some(std::time::Duration::from_secs(600)))
        );
        let err = inactivity_window_from(Some("soon")).unwrap_err();
        assert!(err.contains("NANNA_MAX_INACTIVITY_SECS"), "{err}");
        let err = inactivity_window_from(Some("999999")).unwrap_err();
        assert!(err.contains("NANNA_MAX_INACTIVITY_SECS"), "{err}");
    }

    fn failing_edit_call() -> ChatResponse {
        tool_call_response(
            "edit_file",
            serde_json::json!({"path": "t.txt", "old_string": "missing", "new_string": "beta"}),
        )
    }

    #[tokio::test]
    async fn tool_loop_a_failed_edit_does_not_count_as_progress() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let mut agent = progress_agent(
            vec![
                failing_edit_call(),
                plain_response("I have updated the file."),
                edit_call(),
                plain_response("done"),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(nudge_messages(&agent).len(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("t.txt")).unwrap(),
            "beta\n"
        );
    }

    #[tokio::test]
    async fn tool_loop_gives_up_when_every_edit_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let mut agent = progress_agent(
            vec![
                failing_edit_call(),
                plain_response("I have updated the file."),
                failing_edit_call(),
                plain_response("Updated."),
                plain_response("Really updated."),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let err = agent.run_tool_loop(progress_context()).await.unwrap_err();
        assert!(matches!(err, AgentError::NoProgress { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn state_machine_a_failed_edit_does_not_count_as_progress() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let mut agent = progress_agent(
            vec![
                plain_response("Plan: edit the file"),
                failing_edit_call(),
                plain_response("I have updated the file."),
                plain_response("Updated."),
                plain_response("Really updated."),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let err = agent.run(progress_context()).await.unwrap_err();
        assert!(matches!(err, AgentError::NoProgress { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn tool_loop_a_build_tool_call_does_not_count_as_progress_and_the_nudge_names_only_editors(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = progress_agent(
            vec![
                tool_call_response("cargo_check", serde_json::json!({})),
                plain_response("I will add a test"),
                write_call(),
                plain_response("done"),
            ],
            write_capable_registry(dir.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        let nudges = nudge_messages(&agent);
        assert_eq!(nudges.len(), 1);
        assert!(nudges[0].contains("write_file"), "{}", nudges[0]);
        assert!(!nudges[0].contains("cargo_"), "{}", nudges[0]);
        assert!(!nudges[0].contains("github_"), "{}", nudges[0]);
    }

    #[tokio::test]
    async fn state_machine_fails_when_the_inner_budget_runs_out_without_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut responses = vec![plain_response("Plan: execute the task")];
        responses.extend((0..40).map(|i| plain_response(&format!("I will do it {i}"))));
        responses.push(plain_response("COMPLETE"));
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 50);
        let err = agent.run(progress_context()).await.unwrap_err();
        assert!(
            matches!(err, AgentError::NoProgress { nudges: 32, .. }),
            "{err:?}"
        );
    }

    fn read_call() -> ChatResponse {
        tool_call_response("read_file", serde_json::json!({"path": "a.txt"}))
    }

    fn reads(count: usize) -> Vec<ChatResponse> {
        (0..count).map(|_| read_call()).collect()
    }

    fn cutoff_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        dir
    }

    fn planned(parts: Vec<Vec<ChatResponse>>) -> Vec<ChatResponse> {
        let mut responses = vec![plain_response("Plan: execute the task")];
        responses.extend(parts.into_iter().flatten());
        responses
    }

    #[tokio::test]
    async fn inner_loop_allows_32_turns_without_an_edit() {
        let dir = cutoff_dir();
        let responses = planned(vec![
            reads(31),
            vec![
                write_call(),
                plain_response("done"),
                plain_response("COMPLETE"),
            ],
        ]);
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert_eq!(result.tool_calls_made.len(), 32);
        assert_eq!(result.result_summary, "done");
    }

    #[tokio::test]
    async fn an_edit_resets_the_turn_count() {
        let dir = cutoff_dir();
        let responses = planned(vec![
            reads(20),
            vec![write_call()],
            reads(20),
            vec![plain_response("done"), plain_response("COMPLETE")],
        ]);
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert_eq!(result.tool_calls_made.len(), 41);
        assert_eq!(result.result_summary, "done");
    }

    #[tokio::test]
    async fn the_cutoff_after_an_edit_completes_without_asking_the_model() {
        let dir = cutoff_dir();
        let responses = planned(vec![vec![write_call()], reads(32)]);
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(result.tool_calls_made.len(), 33);
    }

    #[tokio::test]
    async fn a_pass_with_an_edit_is_not_followed_by_another_pass() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let responses = planned(vec![vec![
            edit_call(),
            plain_response("done"),
            plain_response("INCOMPLETE"),
            plain_response("PROCEED"),
            plain_response("Plan: do it again"),
            write_call(),
            plain_response("done twice"),
            plain_response("COMPLETE"),
        ]]);
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(result.result_summary, "done");
        assert_eq!(result.tool_calls_made.len(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("t.txt")).unwrap(),
            "beta\n"
        );
        assert_eq!(
            agent.state_history(),
            [
                AgentState::PlanningEntityModification,
                AgentState::PerformingEntityModification,
                AgentState::UpdatingEntities,
                AgentState::CheckingTaskCompletion,
                AgentState::Completed,
            ]
        );
    }

    #[tokio::test]
    async fn an_edit_pass_on_a_card_that_reaches_the_repository_asks_nothing_more() {
        let dir = tempfile::tempdir().unwrap();
        let responses = planned(vec![vec![write_call(), plain_response("done")]]);
        let mut agent =
            progress_agent(responses, crate::tools::create_tool_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert_eq!(result.result_summary, "done");
    }

    #[tokio::test]
    async fn an_empty_response_after_an_edit_completes_without_asking_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let empty = ChatResponse {
            choices: vec![],
            usage: None,
        };
        let responses = planned(vec![vec![write_call(), empty]]);
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
    }

    #[tokio::test]
    async fn the_cutoff_without_an_edit_is_no_progress() {
        for window in [None, Some(std::time::Duration::from_secs(2700))] {
            let dir = cutoff_dir();
            let responses = planned(vec![reads(40), vec![plain_response("COMPLETE")]]);
            let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
            agent.config.max_inactivity = window;
            let err = agent.run(progress_context()).await.unwrap_err();
            assert!(
                matches!(err, AgentError::NoProgress { nudges: 0, .. }),
                "{err:?}"
            );
            assert_eq!(err.diagnostics().0.len(), 32, "{window:?}");
        }
    }

    #[tokio::test]
    async fn a_pass_after_a_cutoff_starts_with_a_fresh_count() {
        let dir = cutoff_dir();
        let responses = planned(vec![
            reads(32),
            vec![
                plain_response("INCOMPLETE"),
                plain_response("PROCEED"),
                plain_response("Plan: verify"),
            ],
            reads(3),
            vec![plain_response("done"), plain_response("COMPLETE")],
        ]);
        let registry = crate::tools::create_tool_registry(dir.path());
        let mut agent = progress_agent(responses, registry, 2);
        let result = agent.run(progress_context()).await.unwrap();
        assert_eq!(result.tool_calls_made.len(), 35);
        assert_eq!(result.result_summary, "done");
    }

    struct SlowProvider(Arc<MockProvider>);

    #[async_trait]
    impl ModelProvider for SlowProvider {
        async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            self.0.chat(request).await
        }

        async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn health_check(&self) -> ModelResult<()> {
            Ok(())
        }

        fn provider_name(&self) -> &'static str {
            "slow"
        }
    }

    fn slow_agent(root: &std::path::Path, responses: Vec<ChatResponse>) -> AgentLoop {
        let config = AgentConfig {
            max_inactivity: Some(std::time::Duration::from_secs(2700)),
            ..Default::default()
        };
        AgentLoop::with_tools(
            config,
            InMemoryEntityStore::new(),
            Arc::new(SlowProvider(MockProvider::new(responses))),
            write_capable_registry(root),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn the_inactivity_window_ends_the_pass_before_32_turns() {
        let dir = cutoff_dir();
        let mut agent = slow_agent(dir.path(), planned(vec![reads(8)]));
        let err = agent.run(progress_context()).await.unwrap_err();
        assert!(matches!(err, AgentError::NoProgress { .. }), "{err:?}");
        assert_eq!(err.diagnostics().0.len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn the_inactivity_window_runs_from_the_last_edit_and_then_completes() {
        let dir = cutoff_dir();
        let responses = planned(vec![vec![write_call()], reads(5)]);
        let mut agent = slow_agent(dir.path(), responses);
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert_eq!(result.tool_calls_made.len(), 6);
    }

    #[tokio::test]
    async fn tool_loop_does_not_guard_a_card_that_can_reach_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::create_tool_registry(dir.path());
        assert!(registry.get_tool("write_file").is_some());
        assert!(registry.get_tool("github_pr_status").is_some());
        let mut agent = progress_agent(vec![plain_response("PR is green.")], registry, 2);
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    #[tokio::test]
    async fn state_machine_does_not_guard_a_card_that_can_reach_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::create_tool_registry(dir.path());
        let mut agent = progress_agent(
            wrap_with_state_machine_responses(vec![plain_response("PR is green.")]),
            registry,
            2,
        );
        let result = agent.run(progress_context()).await.unwrap();
        assert!(result.task_completed);
        assert!(nudge_messages(&agent).is_empty());
    }

    const REPEATED: &str = "Error: identical to a call that failed; change the arguments.";

    fn tool_messages(agent: &AgentLoop) -> Vec<String> {
        agent
            .conversation_history
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .filter_map(|m| m.content.clone())
            .collect()
    }

    async fn replies_to(state_machine: bool, calls: Vec<ChatResponse>) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let mut calls = calls;
        calls.push(plain_response("CANNOT: enough."));
        let responses = if state_machine {
            wrap_with_state_machine_responses(calls)
        } else {
            calls
        };
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let result = if state_machine {
            agent.run(progress_context()).await
        } else {
            agent.run_tool_loop(progress_context()).await
        };
        let result = result.unwrap();
        let replies = tool_messages(&agent);
        let recorded: Vec<String> = result
            .tool_calls_made
            .iter()
            .map(|c| c.result.clone())
            .collect();
        assert_eq!(recorded, replies);
        replies
    }

    #[tokio::test]
    async fn a_repeated_failing_call_is_answered_as_identical_with_the_original_error() {
        for state_machine in [false, true] {
            let calls = vec![
                failing_edit_call(),
                failing_edit_call(),
                failing_edit_call(),
            ];
            let replies = replies_to(state_machine, calls).await;
            assert_eq!(replies.len(), 3);
            let original = replies[0].strip_prefix("Error: ").unwrap();
            assert!(original.contains("matched 0 times"), "{original}");
            for repeat in &replies[1..] {
                assert_eq!(
                    repeat,
                    &format!("{REPEATED} The original error: {original}"),
                    "state_machine={state_machine}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_different_call_or_a_changed_error_is_shown_as_it_is() {
        let other = tool_call_response(
            "edit_file",
            serde_json::json!({"path": "t.txt", "old_string": "absent", "new_string": "beta"}),
        );
        let rewrite = tool_call_response(
            "write_file",
            serde_json::json!({"path": "t.txt", "content": "missing missing\n", "overwrite": true}),
        );
        let calls = vec![
            failing_edit_call(),
            other,
            rewrite,
            failing_edit_call(),
            failing_edit_call(),
        ];
        let replies = replies_to(false, calls).await;
        assert!(
            !replies[1].contains("identical to a call"),
            "{}",
            replies[1]
        );
        assert!(
            replies[3].starts_with("Error: Invalid arguments"),
            "{}",
            replies[3]
        );
        assert!(replies[3].contains("matched 2 times"), "{}", replies[3]);
        assert!(replies[4].starts_with(REPEATED), "{}", replies[4]);
        assert!(replies[4].contains("matched 2 times"), "{}", replies[4]);
    }

    #[tokio::test]
    async fn a_repeated_successful_call_is_not_marked() {
        let read = || tool_call_response("read_file", serde_json::json!({"path": "t.txt"}));
        let replies = replies_to(false, vec![read(), read()]).await;
        assert_eq!(replies[0], replies[1]);
        assert!(
            replies[1].starts_with("t.txt, lines 1-1 of 1:"),
            "{}",
            replies[1]
        );
    }

    #[tokio::test]
    async fn a_repeated_denied_call_is_still_refused_by_the_registry_and_marked() {
        let workspace = tempfile::tempdir().unwrap();
        let denied = || {
            tool_call_response(
                "write_file",
                serde_json::json!({"path": "Cargo.toml", "content": "x"}),
            )
        };
        let mut agent = progress_agent(
            vec![denied(), denied(), plain_response("CANNOT: refused.")],
            scoped_write_registry(workspace.path()),
            2,
        );
        let result = agent.run_tool_loop(progress_context()).await.unwrap();
        assert_eq!(result.denials.len(), 2);
        let replies = tool_messages(&agent);
        let original = replies[0].strip_prefix("Error: ").expect(&replies[0]);
        assert_eq!(
            replies[1],
            format!("{REPEATED} The original error: {original}")
        );
    }

    fn no_progress(err: &AgentError) -> (&NoProgressDetail, String) {
        match err {
            AgentError::NoProgress { detail, .. } => (detail, err.to_string()),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn the_turn_limit_is_reported_with_failed_edits_and_the_last_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let responses = planned(vec![(0..40).map(|_| failing_edit_call()).collect()]);
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let err = agent.run(progress_context()).await.unwrap_err();
        let (detail, message) = no_progress(&err);
        assert_eq!(detail.limit, ProgressLimit::Turns);
        assert_eq!(detail.turns, 32);
        assert_eq!(detail.failed_edits, 32);
        let last = detail.last_tool_error.as_deref().unwrap();
        assert!(
            last.starts_with("Invalid arguments: old_string matched 0 times"),
            "{last}"
        );
        for part in [
            "Ended by: 32 model turns passed without an edit.",
            "Model turns used: 32.",
            "Failed edits: 32.",
            "Last tool error: Invalid arguments: old_string matched 0 times",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert!(message.chars().count() < 1000, "{message}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_window_is_reported_and_an_empty_last_message_is_left_out() {
        let dir = cutoff_dir();
        std::fs::write(dir.path().join("t.txt"), "alpha\n").unwrap();
        let mut responses = vec![plain_response("")];
        responses.extend((0..8).map(|_| failing_edit_call()));
        let mut agent = slow_agent(dir.path(), responses);
        let err = agent.run(progress_context()).await.unwrap_err();
        let (detail, message) = no_progress(&err);
        assert_eq!(detail.limit, ProgressLimit::Window { secs: 2700 });
        assert_eq!(detail.turns, 4);
        assert_eq!(detail.failed_edits, 4);
        assert!(
            message.contains("Ended by: the 2700s inactivity window passed without an edit."),
            "{message}"
        );
        assert!(!message.contains("Last message"), "{message}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_after_the_window_closed_reports_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = slow_agent(
            dir.path(),
            (0..6).map(|_| plain_response("Soon.")).collect(),
        );
        let err = agent.run_tool_loop(progress_context()).await.unwrap_err();
        let (detail, message) = no_progress(&err);
        assert_eq!(detail.limit, ProgressLimit::Window { secs: 2700 });
        assert_eq!(detail.turns, 5);
        assert_eq!(detail.failed_edits, 0);
        assert_eq!(detail.last_tool_error, None);
        assert!(!message.contains("Last tool error"), "{message}");
        assert!(message.ends_with("Last message: Soon."), "{message}");
    }

    #[tokio::test]
    async fn the_reminder_limit_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let missing = tool_call_response("read_file", serde_json::json!({"path": "none.txt"}));
        let mut responses = vec![missing];
        responses.extend((0..3).map(|_| plain_response("Soon.")));
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let err = agent.run_tool_loop(progress_context()).await.unwrap_err();
        let (detail, message) = no_progress(&err);
        assert_eq!(detail.limit, ProgressLimit::Reminders);
        assert_eq!(detail.turns, 4);
        assert_eq!(detail.failed_edits, 0);
        assert!(detail.last_tool_error.is_some());
        assert!(
            message.contains("Ended by: the model stopped again after the last reminder."),
            "{message}"
        );
    }

    #[tokio::test]
    async fn an_empty_response_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let empty = ChatResponse {
            choices: vec![],
            usage: None,
        };
        let responses = planned(vec![vec![empty]]);
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 2);
        let err = agent.run(progress_context()).await.unwrap_err();
        let (detail, message) = no_progress(&err);
        assert_eq!(detail.limit, ProgressLimit::EmptyResponse);
        assert!(
            message.contains("Ended by: the model returned an empty response."),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_long_tool_error_is_bounded_in_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let long = tool_call_response(
            "read_file",
            serde_json::json!({"path": format!("{}.txt", "n".repeat(3000))}),
        );
        let unknown = tool_call_response(&"u".repeat(3000), serde_json::json!({}));
        let mut responses = vec![long, unknown];
        responses.push(plain_response("Soon."));
        let mut agent = progress_agent(responses, write_capable_registry(dir.path()), 0);
        let err = agent.run_tool_loop(progress_context()).await.unwrap_err();
        let (detail, _) = no_progress(&err);
        let kept = detail.last_tool_error.as_deref().unwrap();
        assert_eq!(kept.chars().count(), 500, "{kept}");
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Encode the legal transitions from ARCHITECTURE.md as a numeric table
    /// so kani can exhaustively verify that is_legal_transition accepts
    /// exactly the correct pairs and rejects everything else.
    fn state_index(s: &AgentState) -> u8 {
        match s {
            AgentState::EnrichingEntities => 0,
            AgentState::PlanningEntityModification => 1,
            AgentState::PerformingEntityModification => 2,
            AgentState::UpdatingEntities => 3,
            AgentState::CheckingTaskCompletion => 4,
            AgentState::EntityModificationDecision => 5,
            AgentState::QueryingEntities => 6,
            AgentState::Completed => 7,
            AgentState::Error(_) => 8,
        }
    }

    fn state_from_index(i: u8) -> AgentState {
        match i {
            0 => AgentState::EnrichingEntities,
            1 => AgentState::PlanningEntityModification,
            2 => AgentState::PerformingEntityModification,
            3 => AgentState::UpdatingEntities,
            4 => AgentState::CheckingTaskCompletion,
            5 => AgentState::EntityModificationDecision,
            6 => AgentState::QueryingEntities,
            7 => AgentState::Completed,
            _ => AgentState::Error("test".to_string()),
        }
    }

    /// The allowed non-error edges (from_index, to_index).
    const LEGAL_EDGES: [(u8, u8); 8] = [
        (0, 1), // EnrichingEntities → PlanningEntityModification
        (1, 2), // PlanningEntityModification → PerformingEntityModification
        (2, 3), // PerformingEntityModification → UpdatingEntities
        (3, 4), // UpdatingEntities → CheckingTaskCompletion
        (4, 7), // CheckingTaskCompletion → Completed
        (4, 5), // CheckingTaskCompletion → EntityModificationDecision
        (5, 6), // EntityModificationDecision → QueryingEntities
        (5, 1), // EntityModificationDecision → PlanningEntityModification
    ];

    /// Verify that is_legal_transition is consistent with the architecture
    /// diagram for all non-error state pairs.
    #[kani::proof]
    #[kani::unwind(2)]
    fn legal_transitions_match_architecture() {
        let from_idx: u8 = kani::any();
        kani::assume(from_idx <= 8);
        let to_idx: u8 = kani::any();
        kani::assume(to_idx <= 7); // don't generate Error as target (tested separately)

        let from = state_from_index(from_idx);
        let to = state_from_index(to_idx);

        let result = AgentLoop::is_legal_transition(&from, &to);

        // Any state can transition to Error
        // For non-error targets, only LEGAL_EDGES are allowed
        let expected = LEGAL_EDGES
            .iter()
            .any(|&(f, t)| f == from_idx && t == to_idx);
        assert_eq!(result, expected, "Mismatch for ({from_idx} -> {to_idx})");
    }

    /// Any state may transition to Error.
    #[kani::proof]
    #[kani::unwind(2)]
    fn any_state_can_error() {
        let from_idx: u8 = kani::any();
        kani::assume(from_idx <= 8);
        let from = state_from_index(from_idx);
        let to = AgentState::Error("fail".to_string());
        assert!(AgentLoop::is_legal_transition(&from, &to));
    }

    /// Completed and Error are terminal: no legal non-error successor.
    #[kani::proof]
    #[kani::unwind(2)]
    fn completed_is_terminal() {
        let to_idx: u8 = kani::any();
        kani::assume(to_idx <= 7);
        let to = state_from_index(to_idx);
        let from = AgentState::Completed;
        assert!(
            !AgentLoop::is_legal_transition(&from, &to),
            "Completed should have no non-error successors"
        );
    }

    /// QueryingEntities can only go back to EntityModificationDecision.
    #[kani::proof]
    #[kani::unwind(2)]
    fn querying_only_returns_to_decision() {
        let to_idx: u8 = kani::any();
        kani::assume(to_idx <= 7);
        let to = state_from_index(to_idx);
        let from = AgentState::QueryingEntities;
        let result = AgentLoop::is_legal_transition(&from, &to);
        let expected = to_idx == 5; // EntityModificationDecision
        assert_eq!(result, expected);
    }
}
