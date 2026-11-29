use crate::agent::context_window::DEFAULT_CONTEXT_CHARS;
use crate::agent::prompt::{assemble_system_prompt, PromptParts};
use crate::agent::report::{AgentRunReport, TokenUsageDto, ToolCallSummary};
use crate::agent::swe_loop::{
    no_progress_classification, Interrupt, LoopLimits, LoopOutcome, ModelFailure, SweLoop, SweRun,
    TranscriptSink,
};
use crate::agent::worktree_diff::Snapshot;
use crate::core_tools::build_core_tool;
use crate::effects_audit::{audit_effects, EffectsAudit, EffectsInput};
use crate::plugins::load::plugin_set;
use crate::plugins::render::{render_capabilities, render_composition, RenderedAgent};
use crate::plugins::types::Composition;
use crate::tool_contract::{BuildState, FinishClaim, FinishSlot};
use crate::tools::{checkout_protection, ToolRegistry};
use model::provider::ModelProvider;
use model::types::MessageRole;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const REPORT_SCHEMA_VERSION: u32 = 2;
const CLI_ROLE: &str = "implementer";
const OUTPUT_RESERVE_TOKENS: u32 = 2_048;
const CHARS_PER_TOKEN: usize = 3;
const MIN_CONTEXT_CHARS: usize = 4_000;
const MAX_LISTED_ENTRIES: usize = 100;
const MODEL_RETRIES: u32 = 3;
pub const DEFAULT_CONNECTION_RETRIES: u32 = 10;
const GUIDANCE_SHARE: usize = 4;
const GUIDANCE_CUT: &str = "\n[repository guidance cut to fit the context window]";

pub struct CliSpec {
    pub prompt: String,
    pub model: String,
    pub work_dir: PathBuf,
    pub tools: bool,
    pub max_iterations: usize,
    pub num_ctx: u32,
    pub max_wall_clock: Option<Duration>,
    pub max_inactivity: Option<Duration>,
    pub model_timeout_secs: u64,
    pub connection_retries: u32,
    pub guidance: String,
    pub transcript: Option<Arc<dyn TranscriptSink>>,
    pub interrupt: Option<Interrupt>,
}

pub fn limits_json(
    max_iterations: usize,
    max_wall_clock: Option<Duration>,
    max_inactivity: Option<Duration>,
    model_timeout_secs: Option<u64>,
    context_budget_chars: Option<usize>,
    connection_retries: u32,
) -> Value {
    json!({
        "max_iterations": max_iterations,
        "max_wall_clock_secs": seconds(max_wall_clock),
        "max_inactivity_secs": seconds(max_inactivity),
        "model_timeout_secs": model_timeout_secs,
        "model_retries": MODEL_RETRIES,
        "model_connection_retries": connection_retries,
        "context_budget_chars": context_budget_chars,
    })
}

impl CliSpec {
    fn limits(&self, budget: Option<usize>) -> Value {
        limits_json(
            self.max_iterations,
            self.max_wall_clock,
            self.max_inactivity,
            Some(self.model_timeout_secs),
            budget,
            self.connection_retries,
        )
    }

    fn note(&self, event: &str, data: Value) {
        if let Some(sink) = &self.transcript {
            sink.record(event, data);
        }
    }

    fn note_end(
        &self,
        reason: TerminalReason,
        detail: &Option<String>,
        iterations: usize,
        wall_time: Duration,
        token_usage: Option<&TokenUsageDto>,
    ) {
        self.note(
            "run_end",
            json!({
                "terminal_reason": reason.as_str(),
                "error_detail": detail,
                "iterations": iterations,
                "wall_time_ms": wall_time.as_millis() as u64,
                "token_usage": token_usage,
            }),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReason {
    Completed,
    Blocked,
    NoProgress,
    InactivityTimeout,
    WallClockExceeded,
    MaxIterations,
    Escalated,
    ModelUnreachable,
    ModelNotFound,
    ModelRequestTimeout,
    ModelError,
    SetupError,
    Interrupted,
}

impl TerminalReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::NoProgress => "no_progress",
            Self::InactivityTimeout => "inactivity_timeout",
            Self::WallClockExceeded => "wall_clock_exceeded",
            Self::MaxIterations => "max_iterations",
            Self::Escalated => "escalated",
            Self::ModelUnreachable => "model_unreachable",
            Self::ModelNotFound => "model_not_found",
            Self::ModelRequestTimeout => "model_request_timeout",
            Self::ModelError => "model_error",
            Self::SetupError => "setup_error",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_infrastructure(self) -> bool {
        matches!(
            self,
            Self::ModelUnreachable
                | Self::ModelNotFound
                | Self::ModelRequestTimeout
                | Self::ModelError
                | Self::SetupError
                | Self::Interrupted
        )
    }
}

pub struct CliReport {
    pub base: AgentRunReport,
    pub reason: TerminalReason,
    pub error_detail: Option<String>,
    pub wall_time: Duration,
    pub model: String,
    pub limits: Value,
    pub ledger: Vec<(u64, Option<bool>, Value)>,
    pub effects_audit: Option<EffectsAudit>,
}

impl CliReport {
    pub fn setup_error(model: &str, detail: impl Into<String>, limits: Value) -> Self {
        let detail = detail.into();
        Self {
            base: base_report(false, 0, detail.clone(), None, Vec::new()),
            reason: TerminalReason::SetupError,
            error_detail: Some(detail),
            wall_time: Duration::ZERO,
            model: model.to_string(),
            limits,
            ledger: Vec::new(),
            effects_audit: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut report = serde_json::to_value(&self.base).unwrap_or_else(|_| json!({}));
        if let Some(calls) = report["tool_calls"].as_array_mut() {
            for (call, (seq, ok, error_code)) in calls.iter_mut().zip(&self.ledger) {
                call["seq"] = json!(seq);
                call["ok"] = json!(ok);
                call["error_code"] = error_code.clone();
            }
        }
        report["terminal_reason"] = json!(self.reason.as_str());
        report["infrastructure_failure"] = json!(self.reason.is_infrastructure());
        report["error_detail"] = json!(self.error_detail);
        report["wall_time_ms"] = json!(self.wall_time.as_millis() as u64);
        report["model"] = json!(self.model);
        report["limits"] = self.limits.clone();
        report["effects_audit"] = json!(self.effects_audit);
        report
    }

    pub fn write_to_path(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(&self.to_json())?;
        std::fs::write(path, text)
    }
}

fn base_report(
    completed: bool,
    iterations: usize,
    summary: String,
    token_usage: Option<TokenUsageDto>,
    tool_calls: Vec<ToolCallSummary>,
) -> AgentRunReport {
    AgentRunReport {
        schema_version: REPORT_SCHEMA_VERSION,
        task_completed: completed,
        iterations,
        final_state: if completed { "Completed" } else { "Failed" }.to_string(),
        result_summary: summary,
        token_usage,
        tool_calls,
    }
}

pub fn context_budget(num_ctx: u32, tool_definition_chars: usize) -> usize {
    let window = num_ctx.saturating_sub(OUTPUT_RESERVE_TOKENS) as usize * CHARS_PER_TOKEN;
    window
        .saturating_sub(tool_definition_chars)
        .max(MIN_CONTEXT_CHARS.min(DEFAULT_CONTEXT_CHARS))
}

pub fn choose_stack(detected: &[&str]) -> String {
    detected
        .iter()
        .find(|name| !matches!(**name, "nix" | "generic"))
        .or_else(|| detected.first())
        .map_or_else(|| "generic".to_string(), |name| name.to_string())
}

fn render_for_checkout(root: &Path) -> Result<RenderedAgent, String> {
    let set = plugin_set(Some(root)).map_err(|error| error.to_string())?;
    let stack_name = choose_stack(&set.detect(root));
    let mut stack = set
        .stacks
        .get(&stack_name)
        .ok_or_else(|| format!("stack `{stack_name}` is not defined"))?
        .value
        .clone();
    stack.verbs.clear();
    let role = set
        .roles
        .get(CLI_ROLE)
        .ok_or_else(|| format!("role `{CLI_ROLE}` is not defined"))?;
    let composition = Composition {
        name: format!("{stack_name}-{CLI_ROLE}"),
        role: CLI_ROLE.to_string(),
        stack: stack_name,
        description: None,
        max_effect: None,
        limits: None,
    };
    let mut rendered =
        render_composition(&role.value, &stack, &composition).map_err(|error| error.to_string())?;
    rendered.write_paths = vec!["**".to_string()];
    rendered.read_paths = vec!["**".to_string()];
    for path in [".git/**", ".nanna/**"] {
        if !rendered.protected.iter().any(|have| have == path) {
            rendered.protected.push(path.to_string());
        }
    }
    Ok(rendered)
}

fn core_registry(
    root: &Path,
    rendered: &RenderedAgent,
    finish: &FinishSlot,
) -> Result<ToolRegistry, String> {
    let protected = checkout_protection(root).map_err(|error| error.to_string())?;
    let mut registry = ToolRegistry::new();
    for tool in &rendered.tools {
        let built = build_core_tool(&tool.name, root, None, protected.clone(), finish.clone());
        if let Some(built) = built {
            registry.register(built);
        }
    }
    Ok(registry)
}

fn top_level(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| {
            let mut name = entry.file_name().to_string_lossy().to_string();
            if entry.path().is_dir() {
                name.push('/');
            }
            name
        })
        .filter(|name| name != ".git/")
        .collect();
    names.sort();
    names.truncate(MAX_LISTED_ENTRIES);
    names
}

pub fn bounded_guidance(guidance: &str, budget: usize) -> String {
    let limit = budget / GUIDANCE_SHARE;
    match guidance.char_indices().nth(limit) {
        Some((byte, _)) => format!("{}{GUIDANCE_CUT}", &guidance[..byte]),
        None => guidance.to_string(),
    }
}

fn system_prompt(
    spec: &CliSpec,
    rendered: &RenderedAgent,
    registry: &ToolRegistry,
    budget: usize,
) -> String {
    let definitions = registry.get_definitions();
    let tools: Vec<(&str, &str)> = definitions
        .iter()
        .map(|definition| {
            let description = definition.function.description.as_str();
            let first = description
                .split_once(". ")
                .map_or(description, |(first, _)| first);
            (definition.function.name.as_str(), first)
        })
        .collect();
    assemble_system_prompt(&PromptParts {
        card_prompt: &rendered.system_prompt,
        capability_block: &render_capabilities(rendered),
        top_level_listing: &top_level(&spec.work_dir),
        tools: &tools,
        guidance: &bounded_guidance(&spec.guidance, budget),
        topology: "",
    })
}

fn seconds(duration: Option<Duration>) -> Value {
    json!(duration.map(|duration| duration.as_secs()))
}

fn terminal(outcome: &LoopOutcome) -> (TerminalReason, String, Option<String>) {
    match outcome {
        LoopOutcome::Completed(claim) => (TerminalReason::Completed, claim.summary.clone(), None),
        LoopOutcome::Blocked(reason) => (TerminalReason::Blocked, reason.clone(), None),
        LoopOutcome::NoProgress { last_message, .. } => (
            TerminalReason::NoProgress,
            "the model replied twice without calling a tool".to_string(),
            Some(last_message.clone()).filter(|message| !message.is_empty()),
        ),
        LoopOutcome::Inactive { elapsed, window } => {
            let detail = no_progress_classification(*elapsed, *window);
            (
                TerminalReason::InactivityTimeout,
                detail.clone(),
                Some(detail),
            )
        }
        LoopOutcome::WallClockExceeded { elapsed, limit } => {
            let detail = format!(
                "the wall-clock cap of {}s passed after {}s",
                limit.as_secs(),
                elapsed.as_secs()
            );
            (
                TerminalReason::WallClockExceeded,
                detail.clone(),
                Some(detail),
            )
        }
        LoopOutcome::MaxIterations => (
            TerminalReason::MaxIterations,
            "the iteration limit was reached".to_string(),
            None,
        ),
        LoopOutcome::Escalated { tool } => (
            TerminalReason::Escalated,
            format!("a call to {tool} was escalated"),
            None,
        ),
        LoopOutcome::Interrupted { signal } => {
            let detail = format!("the run was interrupted by {signal}");
            (TerminalReason::Interrupted, detail.clone(), Some(detail))
        }
        LoopOutcome::ModelFailed { failure, detail } => {
            let reason = match failure {
                ModelFailure::Unreachable => TerminalReason::ModelUnreachable,
                ModelFailure::NotFound => TerminalReason::ModelNotFound,
                ModelFailure::RequestTimeout => TerminalReason::ModelRequestTimeout,
                ModelFailure::Setup => TerminalReason::SetupError,
                ModelFailure::Other => TerminalReason::ModelError,
            };
            (reason, detail.clone(), Some(detail.clone()))
        }
    }
}

fn summaries(run: &SweRun) -> Vec<ToolCallSummary> {
    run.ledger
        .iter()
        .map(|record| ToolCallSummary {
            tool_name: record.tool_name.clone(),
            call_id: record.call_id.clone(),
            arguments: record.arguments.clone(),
            result: record.result.clone(),
            effect: record.effect.clone(),
        })
        .collect()
}

fn audit(
    spec: &CliSpec,
    before: Option<&Snapshot>,
    claim: Option<FinishClaim>,
    run: &SweRun,
) -> Option<EffectsAudit> {
    let diff = before?.diff_to_worktree()?;
    Some(audit_effects(&EffectsInput {
        task_text: &spec.prompt,
        claim,
        ledger: &run.ledger,
        diff,
        baseline: BuildState::NotRun,
        final_state: BuildState::NotRun,
        write_globs: &[],
        write_capable: true,
    }))
}

async fn single_reply(spec: CliSpec, provider: Arc<dyn ModelProvider>) -> CliReport {
    let started = Instant::now();
    let limits = spec.limits(None);
    spec.note(
        "run_start",
        json!({
            "model": spec.model,
            "prompt": spec.prompt,
            "system_prompt": spec.guidance,
            "tools": [],
            "limits": limits,
            "num_ctx": spec.num_ctx,
        }),
    );
    let mut swe = SweLoop::new(
        provider,
        ToolRegistry::new(),
        spec.guidance.clone(),
        FinishSlot::default(),
        LoopLimits {
            max_iterations: 1,
            max_inactivity: spec.max_inactivity,
            max_context_chars: context_budget(spec.num_ctx, 0),
            max_wall_clock: spec.max_wall_clock,
        },
    )
    .with_model_name(spec.model.clone())
    .with_model_retries(MODEL_RETRIES)
    .with_connection_retries(spec.connection_retries);
    if let Some(interrupt) = &spec.interrupt {
        swe = swe.with_interrupt(interrupt.clone());
    }
    if let Some(sink) = &spec.transcript {
        swe = swe.with_transcript(sink.clone());
    }
    let run = swe.run(&spec.prompt).await;
    let reply = run
        .conversation
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::Assistant)
        .and_then(|message| message.content.clone());
    let (reason, summary, detail) = match reply {
        Some(text) if run.iterations > 0 => (TerminalReason::Completed, text, None),
        _ => terminal(&run.outcome),
    };
    let token_usage = run.usage.as_ref().map(TokenUsageDto::from);
    let wall_time = started.elapsed();
    spec.note_end(
        reason,
        &detail,
        run.iterations,
        wall_time,
        token_usage.as_ref(),
    );
    CliReport {
        base: base_report(
            reason == TerminalReason::Completed,
            run.iterations,
            summary,
            token_usage,
            Vec::new(),
        ),
        reason,
        error_detail: detail,
        wall_time,
        model: spec.model,
        limits,
        ledger: Vec::new(),
        effects_audit: None,
    }
}

pub async fn run_cli_agent(spec: CliSpec, provider: Arc<dyn ModelProvider>) -> CliReport {
    if !spec.tools {
        return single_reply(spec, provider).await;
    }
    let started = Instant::now();
    let finish = FinishSlot::default();
    let built = render_for_checkout(&spec.work_dir).and_then(|rendered| {
        let registry = core_registry(&spec.work_dir, &rendered, &finish)?;
        Ok((rendered, registry))
    });
    let (rendered, registry) = match built {
        Ok(built) => built,
        Err(detail) => {
            let report = CliReport::setup_error(&spec.model, detail, spec.limits(None));
            spec.note_end(report.reason, &report.error_detail, 0, Duration::ZERO, None);
            return report;
        }
    };
    let tool_chars =
        serde_json::to_string(&registry.get_definitions()).map_or(0, |text| text.chars().count());
    let budget = context_budget(spec.num_ctx, tool_chars);
    let limits = spec.limits(Some(budget));
    let prompt = system_prompt(&spec, &rendered, &registry, budget);
    let tool_names: Vec<String> = registry
        .get_definitions()
        .into_iter()
        .map(|definition| definition.function.name)
        .collect();
    spec.note(
        "run_start",
        json!({
            "model": spec.model,
            "prompt": spec.prompt,
            "system_prompt": prompt,
            "tools": tool_names,
            "limits": limits,
            "num_ctx": spec.num_ctx,
        }),
    );
    let before = Snapshot::take(&spec.work_dir);
    let mut swe = SweLoop::new(
        provider,
        registry,
        prompt,
        finish,
        LoopLimits {
            max_iterations: spec.max_iterations,
            max_inactivity: spec.max_inactivity,
            max_context_chars: budget,
            max_wall_clock: spec.max_wall_clock,
        },
    )
    .with_model_name(spec.model.clone())
    .with_model_retries(MODEL_RETRIES)
    .with_connection_retries(spec.connection_retries);
    if let Some(interrupt) = &spec.interrupt {
        swe = swe.with_interrupt(interrupt.clone());
    }
    if let Some(sink) = &spec.transcript {
        swe = swe.with_transcript(sink.clone());
    }
    let run = swe.run(&spec.prompt).await;
    let (reason, summary, detail) = terminal(&run.outcome);
    let claim = match &run.outcome {
        LoopOutcome::Completed(claim) => Some(claim.clone()),
        _ => None,
    };
    let effects_audit = audit(&spec, before.as_ref(), claim, &run);
    let token_usage = run.usage.as_ref().map(TokenUsageDto::from);
    let wall_time = started.elapsed();
    spec.note_end(
        reason,
        &detail,
        run.iterations,
        wall_time,
        token_usage.as_ref(),
    );
    let ledger = run
        .ledger
        .iter()
        .map(|record| {
            let outcome = record.outcome.as_ref();
            (
                record.seq,
                outcome.map(|outcome| outcome.ok),
                json!(outcome.and_then(|outcome| outcome.error_code)),
            )
        })
        .collect();
    CliReport {
        base: base_report(
            reason == TerminalReason::Completed,
            run.iterations,
            summary,
            token_usage,
            summaries(&run),
        ),
        reason,
        error_detail: detail,
        wall_time,
        model: spec.model,
        limits,
        ledger,
        effects_audit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_context_budget_follows_the_window_and_the_tool_schemas() {
        assert_eq!(context_budget(16_384, 3_000), (16_384 - 2_048) * 3 - 3_000);
        assert_eq!(context_budget(65_536, 3_000), (65_536 - 2_048) * 3 - 3_000);
        assert_eq!(context_budget(2_048, 3_000), 4_000);
    }

    #[test]
    fn a_language_stack_wins_over_nix_and_nothing_detected_is_generic() {
        assert_eq!(choose_stack(&["nix", "rust-cargo"]), "rust-cargo");
        assert_eq!(choose_stack(&["nix"]), "nix");
        assert_eq!(choose_stack(&[]), "generic");
    }

    #[test]
    fn only_model_and_setup_failures_are_infrastructure() {
        let infrastructure = [
            TerminalReason::Interrupted,
            TerminalReason::ModelUnreachable,
            TerminalReason::ModelNotFound,
            TerminalReason::ModelRequestTimeout,
            TerminalReason::ModelError,
            TerminalReason::SetupError,
        ];
        let attempts = [
            TerminalReason::Completed,
            TerminalReason::Blocked,
            TerminalReason::NoProgress,
            TerminalReason::InactivityTimeout,
            TerminalReason::WallClockExceeded,
            TerminalReason::MaxIterations,
            TerminalReason::Escalated,
        ];
        assert!(infrastructure.iter().all(|r| r.is_infrastructure()));
        assert!(attempts.iter().all(|r| !r.is_infrastructure()));
    }
}
