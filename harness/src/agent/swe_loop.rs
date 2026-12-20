use super::{
    inactivity_window_from, is_refusal, DEFAULT_INACTIVITY_SECS, DEFAULT_MODEL, FILE_EDIT_TOOLS,
    INACTIVITY_ENV,
};
use crate::action_auditor::ActionDenied;
use crate::agent::context_window::{conversation_chars, fit_context, DEFAULT_CONTEXT_CHARS};
use crate::agent::render::render_for_model;
use crate::effects::EffectRecord;
use crate::entities::context::types::ToolCallRecord;
use crate::race::{first_of, Either};
use crate::tool_contract::{EditObserver, ErrorCode, FinishClaim, FinishSlot, ToolOutcome};
use crate::tools::{ToolError, ToolRegistry};
use model::provider::{ModelError, ModelProvider};
use model::types::{ChatMessage, ChatRequest, FinishReason, ToolCall, Usage};
use serde_json::{json, Value};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

const DEFAULT_MAX_ITERATIONS: usize = 200;
const FINISH_TOOL: &str = "finish";

pub fn resolve_inactivity(
    card_limit: Option<u64>,
    env: Option<&str>,
    task_override: Option<u64>,
) -> Option<Duration> {
    let env_value = env
        .and_then(|raw| inactivity_window_from(Some(raw)).ok())
        .map(|window| window.map_or(0, |d| d.as_secs()));
    let base = card_limit.or(env_value).unwrap_or(DEFAULT_INACTIVITY_SECS);
    let base = (base > 0).then_some(base);
    let effective = match (base, task_override) {
        (Some(card), Some(task)) if task > 0 => Some(card.min(task)),
        (None, Some(task)) if task > 0 => Some(task),
        (base, _) => base,
    };
    effective.map(Duration::from_secs)
}

const COMPACTION_TARGET_TENTHS: usize = 6;

pub fn no_progress_classification(elapsed: Duration, window: Duration) -> String {
    format!(
        "no file edit succeeded and the build state did not improve for {}s (inactivity window {}s). \
         Raise the window with the identity card field `max_inactivity_secs` under [limits], the \
         daemon environment variable {INACTIVITY_ENV}, or lower it per task with the \
         `max_inactivity_secs` argument of assign_task (a task may only lower the card limit). \
         Partial changes remain available through get_task_changes.",
        elapsed.as_secs(),
        window.as_secs()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopLimits {
    pub max_iterations: usize,
    pub max_inactivity: Option<Duration>,
    pub max_context_chars: usize,
    pub max_wall_clock: Option<Duration>,
}

impl Default for LoopLimits {
    fn default() -> Self {
        Self {
            max_iterations: DEFAULT_MAX_ITERATIONS,
            max_context_chars: DEFAULT_CONTEXT_CHARS,
            max_wall_clock: None,
            max_inactivity: resolve_inactivity(
                None,
                std::env::var(INACTIVITY_ENV).ok().as_deref(),
                None,
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopOutcome {
    Completed(FinishClaim),
    Blocked(String),
    NoProgress {
        last_error: Option<ErrorCode>,
        last_message: String,
    },
    Inactive {
        elapsed: Duration,
        window: Duration,
    },
    MaxIterations,
    WallClockExceeded {
        elapsed: Duration,
        limit: Duration,
    },
    ModelFailed {
        failure: ModelFailure,
        detail: String,
    },
    Escalated {
        tool: String,
    },
    Interrupted {
        signal: String,
    },
}

#[derive(Debug, Clone)]
pub struct SweRun {
    pub outcome: LoopOutcome,
    pub ledger: Vec<ToolCallRecord>,
    pub iterations: usize,
    pub conversation: Vec<ChatMessage>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFailure {
    Unreachable,
    NotFound,
    RequestTimeout,
    Setup,
    Other,
}

pub fn classify_model_error(error: &ModelError) -> ModelFailure {
    match error {
        ModelError::Network(network) if network.is_timeout() => ModelFailure::RequestTimeout,
        ModelError::Network(_) => ModelFailure::Unreachable,
        ModelError::ModelNotFound { .. } => ModelFailure::NotFound,
        ModelError::InvalidConfig { .. } => ModelFailure::Setup,
        ModelError::ServiceUnavailable { message } => {
            if message.to_ascii_lowercase().contains("timeout") {
                ModelFailure::RequestTimeout
            } else {
                ModelFailure::Unreachable
            }
        }
        ModelError::Unknown { message }
            if message.contains("404") && message.contains("not found") =>
        {
            ModelFailure::NotFound
        }
        _ => ModelFailure::Other,
    }
}

pub trait TranscriptSink: Send + Sync {
    fn record(&self, event: &str, data: Value);
}

pub struct SweLoop {
    provider: Arc<dyn ModelProvider>,
    registry: ToolRegistry,
    system_prompt: String,
    finish: FinishSlot,
    observer: Option<Arc<dyn EditObserver>>,
    limits: LoopLimits,
    model_name: String,
    transcript: Option<Arc<dyn TranscriptSink>>,
    model_retries: u32,
    connection_retries: Option<u32>,
    interrupt: Option<Interrupt>,
}

struct TurnEntry {
    call: ToolCall,
    outcome: ToolOutcome,
    legacy_raw: Option<String>,
}

const REFUSAL_PREFIX: &str = "finish refused";

fn finish_refusal<'a>(
    history: impl Iterator<Item = (&'a str, &'a ToolOutcome)>,
) -> Option<ToolOutcome> {
    let mut settled = false;
    let mut pending: Option<(&str, &ToolOutcome)> = None;
    let mut any_success = false;
    let mut first_failure: Option<(&str, &ToolOutcome)> = None;
    for (tool, outcome) in history {
        if tool == FINISH_TOOL && outcome.message.starts_with(REFUSAL_PREFIX) {
            settled = true;
            continue;
        }
        if !FILE_EDIT_TOOLS.contains(&tool) {
            continue;
        }
        if outcome.ok {
            any_success = true;
            settled = true;
        } else {
            first_failure.get_or_insert((tool, outcome));
            if !settled {
                pending = Some((tool, outcome));
                settled = true;
            }
        }
    }
    if !any_success {
        let (tool, outcome) = first_failure?;
        return Some(
            ToolOutcome::failure(
                ErrorCode::Denied,
                format!(
                    "{REFUSAL_PREFIX}: no edit has succeeded, so the tree is unchanged. Your last \
                     edit call ({tool}) failed with: {}.",
                    outcome.message
                ),
            )
            .with_hint(
                "retry the edit until it succeeds, or reply CANNOT: <reason> if you cannot make \
                 the change",
            ),
        );
    }
    let (tool, outcome) = pending?;
    Some(
        ToolOutcome::failure(
            ErrorCode::Denied,
            format!(
                "{REFUSAL_PREFIX}: your last edit call ({tool}) failed with: {}. \
                 The change it described was not applied.",
                outcome.message
            ),
        )
        .with_hint(
            "retry the edit and check it succeeded, or call finish again if you accept the \
             tree as it is",
        ),
    )
}

enum TurnEnd {
    Continue,
    Finished(FinishClaim),
    Escalated(String),
    TimedOut,
}

pub type Interrupt = watch::Receiver<Option<String>>;

struct Clock {
    interrupt: Option<Interrupt>,
    window: Option<Duration>,
    wall: Option<Duration>,
    started: Instant,
    last_progress: Instant,
}

impl Clock {
    fn new(window: Option<Duration>, wall: Option<Duration>, interrupt: Option<Interrupt>) -> Self {
        let now = Instant::now();
        Self {
            interrupt,
            window,
            wall,
            started: now,
            last_progress: now,
        }
    }

    fn reset(&mut self) {
        self.last_progress = Instant::now();
    }

    fn deadline(&self) -> Option<Instant> {
        let idle = self.window.map(|window| self.last_progress + window);
        let wall = self.wall.map(|limit| self.started + limit);
        [idle, wall].into_iter().flatten().min()
    }

    fn signal(&self) -> Option<String> {
        self.interrupt
            .as_ref()
            .and_then(|interrupt| interrupt.borrow().clone())
    }

    fn expired(&self) -> bool {
        self.signal().is_some()
            || self
                .deadline()
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    async fn bound<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let timed = async {
            match self.deadline() {
                Some(deadline) => tokio::time::timeout_at(deadline, work).await.ok(),
                None => Some(work.await),
            }
        };
        let Some(mut interrupt) = self.interrupt.clone() else {
            return timed.await;
        };
        let interrupted = async move {
            if interrupt.wait_for(Option::is_some).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        match first_of(interrupted, timed).await {
            Either::Left(()) => None,
            Either::Right(done) => done,
        }
    }

    fn timed_out(&self) -> LoopOutcome {
        if let Some(signal) = self.signal() {
            return LoopOutcome::Interrupted { signal };
        }
        match self.wall {
            Some(limit) if self.started.elapsed() >= limit => LoopOutcome::WallClockExceeded {
                elapsed: self.started.elapsed(),
                limit,
            },
            _ => LoopOutcome::Inactive {
                elapsed: self.last_progress.elapsed(),
                window: self.window.unwrap_or_default(),
            },
        }
    }
}

fn is_unknown_tool(error: &ToolError) -> bool {
    match error {
        ToolError::NotFound { .. } => true,
        ToolError::ScopeDenied(denial) => {
            matches!(denial.reason, crate::scope::DenialReason::ToolNotInScope)
        }
        _ => false,
    }
}

fn parse_typed_outcome(value: &Value) -> Option<ToolOutcome> {
    if value.get("ok").is_some_and(Value::is_boolean) {
        serde_json::from_value(value.clone()).ok()
    } else {
        None
    }
}

fn attach_build_feedback(outcome: &mut ToolOutcome, text: &str) {
    match &mut outcome.data {
        Value::Object(map) => {
            map.insert("build".to_string(), Value::String(text.to_string()));
        }
        Value::Null => outcome.data = json!({"build": text}),
        other => {
            let previous = other.take();
            outcome.data = json!({"result": previous, "build": text});
        }
    }
}

fn touched_path(args: &Value) -> Option<String> {
    ["path", "file_path"]
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

fn changed_content(outcome: &ToolOutcome) -> bool {
    outcome.ok && outcome.data.get("changed") != Some(&Value::Bool(false))
}

impl SweLoop {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        registry: ToolRegistry,
        system_prompt: impl Into<String>,
        finish: FinishSlot,
        limits: LoopLimits,
    ) -> Self {
        Self {
            provider,
            registry,
            system_prompt: system_prompt.into(),
            finish,
            observer: None,
            limits,
            model_name: DEFAULT_MODEL.to_string(),
            transcript: None,
            model_retries: 0,
            connection_retries: None,
            interrupt: None,
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn EditObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn with_model_name(mut self, model_name: impl Into<String>) -> Self {
        self.model_name = model_name.into();
        self
    }

    pub fn with_transcript(mut self, sink: Arc<dyn TranscriptSink>) -> Self {
        self.transcript = Some(sink);
        self
    }

    pub fn with_model_retries(mut self, retries: u32) -> Self {
        self.model_retries = retries;
        self
    }

    pub fn with_connection_retries(mut self, retries: u32) -> Self {
        self.connection_retries = Some(retries);
        self
    }

    pub fn with_interrupt(mut self, interrupt: Interrupt) -> Self {
        self.interrupt = Some(interrupt);
        self
    }

    fn note(&self, event: &str, data: impl FnOnce() -> Value) {
        if let Some(sink) = &self.transcript {
            sink.record(event, data());
        }
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub async fn run(&mut self, user_prompt: &str) -> SweRun {
        let mut conversation = Vec::new();
        if !self.system_prompt.is_empty() {
            conversation.push(ChatMessage::system(&self.system_prompt));
        }
        conversation.push(ChatMessage::user(user_prompt));

        let tool_defs = self.registry.get_definitions();
        let mut clock = Clock::new(
            self.limits.max_inactivity,
            self.limits.max_wall_clock,
            self.interrupt.clone(),
        );
        let mut truncated_in_a_row = 0;
        let mut retries = 0;
        let mut connection_retries = 0;
        let mut view: Vec<ChatMessage> = Vec::new();
        let mut synced = 0;
        let mut ledger: Vec<ToolCallRecord> = Vec::new();
        let mut usage: Option<Usage> = None;
        let mut iterations = 0;
        let mut nudged = false;
        let mut last_failure: Option<(ErrorCode, String)> = None;

        let outcome = loop {
            if iterations >= self.limits.max_iterations {
                break LoopOutcome::MaxIterations;
            }
            if clock.expired() {
                break clock.timed_out();
            }
            view.extend_from_slice(&conversation[synced..]);
            synced = conversation.len();
            self.compact(&mut view, iterations);
            let request =
                ChatRequest::new(&self.model_name, view.clone()).with_tools(tool_defs.clone());
            let asked = Instant::now();
            let response = match clock.bound(self.provider.chat(request)).await {
                Some(Ok(response)) => response,
                Some(Err(error)) => {
                    let failure = classify_model_error(&error);
                    let (attempts, allowed) = match failure {
                        ModelFailure::Unreachable => (
                            Some(&mut connection_retries),
                            self.connection_retries.unwrap_or(self.model_retries),
                        ),
                        ModelFailure::Other => (Some(&mut retries), self.model_retries),
                        _ => (None, 0),
                    };
                    let Some(attempts) = attempts.filter(|attempts| **attempts < allowed) else {
                        break LoopOutcome::ModelFailed {
                            failure,
                            detail: error.to_string(),
                        };
                    };
                    *attempts += 1;
                    let of_this_kind: u32 = *attempts;
                    let attempt = retries + connection_retries;
                    let pause =
                        Duration::from_secs((1 << of_this_kind.min(7)).min(MAX_RETRY_PAUSE_SECS));
                    self.note("model_retry", || {
                        json!({
                            "iteration": iterations + 1,
                            "attempt": attempt,
                            "pause_secs": pause.as_secs(),
                            "error": error.to_string(),
                        })
                    });
                    if clock.bound(tokio::time::sleep(pause)).await.is_none() {
                        break clock.timed_out();
                    }
                    continue;
                }
                None => break clock.timed_out(),
            };
            retries = 0;
            connection_retries = 0;
            iterations += 1;
            let reported = response.usage.clone();
            if let Some(reported) = &reported {
                let total = usage.get_or_insert(Usage {
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    total_tokens: 0,
                });
                total.prompt_tokens += reported.prompt_tokens;
                total.completion_tokens += reported.completion_tokens;
                total.total_tokens += reported.total_tokens;
            }
            let Some(choice) = response.choices.into_iter().next() else {
                break LoopOutcome::ModelFailed {
                    failure: ModelFailure::Other,
                    detail: "Empty response from model".to_string(),
                };
            };
            let cut_off = matches!(choice.finish_reason, Some(FinishReason::Length));
            let message = choice.message;
            let calls = message.tool_calls.clone().unwrap_or_default();
            let text = message.content.clone().unwrap_or_default();
            self.note("model_response", || {
                json!({
                    "iteration": iterations,
                    "content": text,
                    "tool_calls": calls.iter().map(|call| json!({
                        "id": call.id,
                        "name": call.function.name,
                        "arguments": call.function.arguments,
                    })).collect::<Vec<_>>(),
                    "usage": reported,
                    "duration_ms": asked.elapsed().as_millis() as u64,
                })
            });
            conversation.push(message);

            if calls.is_empty() {
                if is_refusal(&text) {
                    break LoopOutcome::Blocked(text.trim()[7..].trim().to_string());
                }
                if iterations >= self.limits.max_iterations {
                    break LoopOutcome::MaxIterations;
                }
                if cut_off || text.trim().is_empty() {
                    truncated_in_a_row += 1;
                    self.note("truncated_reply", || {
                        json!({
                            "iteration": iterations,
                            "reason": if cut_off { "length" } else { "empty" },
                            "consecutive": truncated_in_a_row,
                        })
                    });
                    if truncated_in_a_row >= MAX_TRUNCATED_IN_A_ROW {
                        break LoopOutcome::NoProgress {
                            last_error: last_failure.as_ref().map(|(code, _)| *code),
                            last_message: format!(
                                "{truncated_in_a_row} replies in a row were cut off or empty"
                            ),
                        };
                    }
                    self.note(
                        "nudge",
                        || json!({"iteration": iterations, "text": TRUNCATED_NUDGE}),
                    );
                    conversation.push(ChatMessage::user(TRUNCATED_NUDGE));
                    continue;
                }
                truncated_in_a_row = 0;
                if nudged {
                    break LoopOutcome::NoProgress {
                        last_error: last_failure.as_ref().map(|(code, _)| *code),
                        last_message: last_failure
                            .as_ref()
                            .map(|(_, message)| message.clone())
                            .unwrap_or_default(),
                    };
                }
                nudged = true;
                let nudge = nudge_text(last_failure.as_ref());
                self.note("nudge", || json!({"iteration": iterations, "text": nudge}));
                conversation.push(ChatMessage::user(nudge));
                continue;
            }
            nudged = false;
            truncated_in_a_row = 0;

            match self
                .run_turn(
                    iterations,
                    calls,
                    &mut clock,
                    &mut conversation,
                    &mut ledger,
                    &mut last_failure,
                )
                .await
            {
                TurnEnd::Continue => {}
                TurnEnd::Finished(claim) => break LoopOutcome::Completed(claim),
                TurnEnd::Escalated(tool) => break LoopOutcome::Escalated { tool },
                TurnEnd::TimedOut => break clock.timed_out(),
            }
        };

        SweRun {
            outcome,
            ledger,
            iterations,
            conversation,
            usage,
        }
    }

    fn compact(&self, view: &mut Vec<ChatMessage>, iteration: usize) {
        let before = conversation_chars(view);
        if before <= self.limits.max_context_chars {
            return;
        }
        let target = self.limits.max_context_chars / 10 * COMPACTION_TARGET_TENTHS;
        let compacted = fit_context(view, target);
        let after = conversation_chars(&compacted);
        if after < before {
            let messages_before = view.len();
            *view = compacted;
            self.note("compaction", || {
                json!({
                    "iteration": iteration,
                    "chars_before": before,
                    "chars_after": after,
                    "messages_before": messages_before,
                    "messages_after": view.len(),
                })
            });
        }
    }

    async fn execute_call(&self, call: &ToolCall) -> (ToolOutcome, Option<String>, bool) {
        let result = self
            .registry
            .execute(&call.function.name, call.function.arguments.clone())
            .await;
        match result {
            Ok(value) => match parse_typed_outcome(&value) {
                Some(outcome) => (outcome, None, false),
                None => (
                    ToolOutcome::success(value.clone()),
                    Some(value.to_string()),
                    false,
                ),
            },
            Err(error) => {
                let escalated = matches!(
                    error,
                    ToolError::ActionDenied(ActionDenied::Escalate { .. })
                );
                let outcome = if is_unknown_tool(&error) {
                    let mut names = self.registry.list_tools();
                    names.sort_unstable();
                    ToolOutcome::failure(ErrorCode::UnknownTool, error.to_string())
                        .with_hint(format!("valid tools: {}", names.join(", ")))
                } else {
                    ToolOutcome::from(&error)
                };
                (outcome, None, escalated)
            }
        }
    }

    async fn run_turn(
        &self,
        iteration: usize,
        calls: Vec<ToolCall>,
        clock: &mut Clock,
        conversation: &mut Vec<ChatMessage>,
        ledger: &mut Vec<ToolCallRecord>,
        last_failure: &mut Option<(ErrorCode, String)>,
    ) -> TurnEnd {
        let mut entries: Vec<TurnEntry> = Vec::new();
        let mut touched: Vec<String> = Vec::new();
        let mut last_edit: Option<usize> = None;
        let mut end = TurnEnd::Continue;

        for call in calls {
            let started = Instant::now();
            let Some((mut outcome, legacy_raw, escalated)) =
                clock.bound(self.execute_call(&call)).await
            else {
                end = TurnEnd::TimedOut;
                break;
            };
            cut_error_text(&mut outcome);
            if call.function.name == FINISH_TOOL && outcome.ok {
                let history = entries
                    .iter()
                    .rev()
                    .map(|entry| (entry.call.function.name.as_str(), &entry.outcome))
                    .chain(ledger.iter().rev().filter_map(|record| {
                        record
                            .outcome
                            .as_ref()
                            .map(|outcome| (record.tool_name.as_str(), outcome))
                    }));
                if let Some(refusal) = finish_refusal(history) {
                    if let Ok(mut slot) = self.finish.lock() {
                        slot.take();
                    }
                    outcome = refusal;
                }
            }
            self.note("tool_call", || {
                json!({
                    "iteration": iteration,
                    "call_seq": ledger.len() + entries.len(),
                    "name": call.function.name,
                    "arguments": call.function.arguments,
                    "ok": outcome.ok,
                    "error_code": outcome.error_code,
                    "outcome": outcome,
                    "shown_to_model": render_for_model(&outcome),
                    "duration_ms": started.elapsed().as_millis() as u64,
                })
            });
            let name = call.function.name.as_str();
            if !outcome.ok {
                *last_failure = Some((
                    outcome.error_code.unwrap_or(ErrorCode::ExecFailed),
                    outcome.message.clone(),
                ));
            }
            if FILE_EDIT_TOOLS.contains(&name) && outcome.ok {
                if let Some(path) = touched_path(&call.function.arguments) {
                    if !touched.contains(&path) {
                        touched.push(path);
                    }
                }
                last_edit = Some(entries.len());
                if changed_content(&outcome) {
                    clock.reset();
                }
            }
            let finished = name == FINISH_TOOL && outcome.ok;
            let tool = call.function.name.clone();
            entries.push(TurnEntry {
                call,
                outcome,
                legacy_raw,
            });
            if escalated {
                end = TurnEnd::Escalated(tool);
                break;
            }
            if finished {
                if let Some(claim) = self.finish.lock().ok().and_then(|mut slot| slot.take()) {
                    end = TurnEnd::Finished(claim);
                    break;
                }
            }
        }

        if let (Some(observer), Some(index), TurnEnd::Continue) = (&self.observer, last_edit, &end)
        {
            match clock.bound(observer.after_edits(&touched)).await {
                Some(Some(feedback)) => {
                    attach_build_feedback(&mut entries[index].outcome, &feedback.text);
                    entries[index].legacy_raw = None;
                    if feedback.improved {
                        clock.reset();
                    }
                }
                Some(None) => {}
                None => end = TurnEnd::TimedOut,
            }
        }

        for entry in entries {
            let content = entry
                .legacy_raw
                .clone()
                .unwrap_or_else(|| serde_json::to_string(&entry.outcome).unwrap_or_default());
            conversation.push(ChatMessage::tool_response(
                entry.call.id.clone(),
                render_for_model(&entry.outcome),
            ));
            let effect = self
                .registry
                .effect_class_of(&entry.call.function.name)
                .map(EffectRecord::new);
            ledger.push(ToolCallRecord {
                tool_name: entry.call.function.name,
                arguments: entry.call.function.arguments,
                call_id: entry.call.id,
                result: content,
                effect,
                seq: ledger.len() as u64,
                outcome: Some(entry.outcome),
            });
        }
        end
    }
}

const MAX_RETRY_PAUSE_SECS: u64 = 120;
const MAX_TRUNCATED_IN_A_ROW: u32 = 5;
const TRUNCATED_NUDGE: &str = "Your last reply was cut off or empty. Reply now with one tool call and keep any explanation very short.";
const MAX_ERROR_MESSAGE_CHARS: usize = 500;
const MAX_ERROR_HINT_CHARS: usize = 1_000;

fn cut_to(text: &mut String, limit: usize) {
    if let Some((byte, _)) = text.char_indices().nth(limit) {
        text.truncate(byte);
        text.push('…');
    }
}

fn cut_error_text(outcome: &mut ToolOutcome) {
    cut_to(&mut outcome.message, MAX_ERROR_MESSAGE_CHARS);
    if let Some(hint) = &mut outcome.hint {
        cut_to(hint, MAX_ERROR_HINT_CHARS);
    }
}

fn nudge_text(last_failure: Option<&(ErrorCode, String)>) -> String {
    let failure = match last_failure {
        Some((code, _)) => {
            let code = serde_json::to_value(code)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default();
            format!("Your last failed call returned error_code `{code}`; fix it or ")
        }
        None => String::new(),
    };
    format!(
        "{failure}Do not describe what you will do. Keep calling tools until the work is done, \
         then call `finish`. If the task cannot be done, answer with exactly one sentence \
         starting with `CANNOT:` that says why."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::test_support::{
        multi_call_response, plain_response, scoped_write_registry, scripted_registry,
        tool_call_response, DelayedProvider, MockProvider, ScriptedTool,
    };
    use crate::effects::EffectClass;
    use crate::tool_contract::{BuildState, EditFeedback};
    use crate::tools::ToolError;
    use async_trait::async_trait;
    use model::provider::ModelResult;
    use model::types::{ChatResponse, ModelInfo};
    use std::sync::Mutex;

    fn slot() -> FinishSlot {
        Arc::new(Mutex::new(None))
    }

    fn limits() -> LoopLimits {
        LoopLimits {
            max_iterations: 20,
            max_context_chars: DEFAULT_CONTEXT_CHARS,
            max_inactivity: None,
            max_wall_clock: None,
        }
    }

    fn ok_outcome(data: Value) -> crate::tools::ToolResult<Value> {
        Ok(serde_json::to_value(ToolOutcome::success(data)).unwrap())
    }

    fn err_outcome(code: ErrorCode, message: &str) -> crate::tools::ToolResult<Value> {
        Ok(serde_json::to_value(ToolOutcome::failure(code, message)).unwrap())
    }

    fn finish_tool(slot: &FinishSlot) -> ScriptedTool {
        let slot = slot.clone();
        ScriptedTool::new(
            "finish",
            EffectClass::None,
            vec![ok_outcome(json!({"finished": true}))],
        )
        .on_run(move || {
            *slot.lock().unwrap() = Some(FinishClaim {
                summary: "done".to_string(),
                files_changed: vec!["a.rs".to_string()],
            });
        })
    }

    fn claim() -> FinishClaim {
        FinishClaim {
            summary: "done".to_string(),
            files_changed: vec!["a.rs".to_string()],
        }
    }

    fn edit_tool(results: Vec<crate::tools::ToolResult<Value>>) -> ScriptedTool {
        ScriptedTool::new("edit_file", EffectClass::Workspace, results)
    }

    fn read_tool() -> ScriptedTool {
        ScriptedTool::new("read_file", EffectClass::None, vec![])
    }

    fn edit_args() -> Value {
        json!({"path": "src/lib.rs", "old_string": "a", "new_string": "b"})
    }

    struct ScriptedObserver {
        calls: Mutex<Vec<Vec<String>>>,
        feedback: Mutex<Vec<Option<EditFeedback>>>,
    }

    impl ScriptedObserver {
        fn new(feedback: Vec<Option<EditFeedback>>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                feedback: Mutex::new(feedback),
            })
        }
    }

    #[async_trait]
    impl EditObserver for ScriptedObserver {
        async fn after_edits(&self, touched: &[String]) -> Option<EditFeedback> {
            self.calls.lock().unwrap().push(touched.to_vec());
            let mut feedback = self.feedback.lock().unwrap();
            if feedback.is_empty() {
                None
            } else {
                feedback.remove(0)
            }
        }
    }

    fn feedback(text: &str, improved: bool) -> Option<EditFeedback> {
        Some(EditFeedback {
            text: text.to_string(),
            build: BuildState::Pass,
            improved,
        })
    }

    #[tokio::test]
    async fn finish_with_a_filled_slot_completes_with_the_claim() {
        let finish = slot();
        let registry = scripted_registry(vec![finish_tool(&finish)]);
        let provider = MockProvider::new(vec![tool_call_response("finish", json!({}))]);
        let mut swe = SweLoop::new(provider, registry, "sys", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
        assert_eq!(run.ledger.len(), 1);
        assert_eq!(run.iterations, 1);
    }

    fn failed_edit() -> crate::tools::ToolResult<Value> {
        err_outcome(ErrorCode::InvalidArgs, "missing field `path`")
    }

    fn finish_results(run: &SweRun) -> Vec<bool> {
        run.ledger
            .iter()
            .filter(|record| record.tool_name == "finish")
            .map(|record| record.outcome.as_ref().is_some_and(|outcome| outcome.ok))
            .collect()
    }

    #[tokio::test]
    async fn finish_is_refused_every_time_while_no_edit_has_succeeded() {
        let finish = slot();
        let registry =
            scripted_registry(vec![edit_tool(vec![failed_edit()]), finish_tool(&finish)]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            tool_call_response("finish", json!({})),
            tool_call_response("finish", json!({})),
            tool_call_response("finish", json!({})),
            plain_response("CANNOT: giving up"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish.clone(), limits());

        let run = swe.run("do it").await;

        assert_eq!(finish_results(&run), vec![false, false, false]);
        assert!(!matches!(run.outcome, LoopOutcome::Completed(_)));
        assert!(finish.lock().unwrap().is_none());
        let refusal = run.ledger[1].outcome.as_ref().unwrap();
        assert!(refusal.message.contains("missing field `path`"));
        assert!(refusal.message.contains("no edit has succeeded"));
    }

    #[tokio::test]
    async fn finish_after_a_failed_edit_following_a_success_is_refused_once_then_accepted() {
        let finish = slot();
        let registry = scripted_registry(vec![
            edit_tool(vec![ok_outcome(json!({"changed": true})), failed_edit()]),
            finish_tool(&finish),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            tool_call_response("edit_file", edit_args()),
            tool_call_response("finish", json!({})),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish.clone(), limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
        assert_eq!(run.iterations, 4);
        assert_eq!(finish_results(&run), vec![false, true]);
        let refusal = run.ledger[2].outcome.as_ref().unwrap();
        assert!(refusal.message.contains("edit_file"));
        assert!(refusal.message.contains("missing field `path`"));
    }

    #[tokio::test]
    async fn an_unrelated_denied_finish_does_not_excuse_a_failed_edit() {
        let finish = slot();
        let registry = scripted_registry(vec![
            edit_tool(vec![ok_outcome(json!({"changed": true})), failed_edit()]),
            ScriptedTool::new(
                "finish",
                EffectClass::None,
                vec![
                    err_outcome(ErrorCode::Denied, "scope check failed"),
                    ok_outcome(json!({"finished": true})),
                    ok_outcome(json!({"finished": true})),
                ],
            )
            .on_run({
                let slot = finish.clone();
                move || {
                    *slot.lock().unwrap() = Some(claim());
                }
            }),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            tool_call_response("edit_file", edit_args()),
            tool_call_response("finish", json!({})),
            tool_call_response("finish", json!({})),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(finish_results(&run), vec![false, false, true]);
        let refusal = run.ledger[3].outcome.as_ref().unwrap();
        assert!(refusal.message.starts_with("finish refused"));
    }

    #[tokio::test]
    async fn a_refused_finish_leaves_no_claim_behind() {
        let finish = slot();
        let registry =
            scripted_registry(vec![edit_tool(vec![failed_edit()]), finish_tool(&finish)]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            tool_call_response("finish", json!({})),
            plain_response("CANNOT: giving up"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish.clone(), limits());

        let run = swe.run("do it").await;

        assert!(!matches!(run.outcome, LoopOutcome::Completed(_)));
        assert!(finish.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn finish_after_a_failed_edit_in_the_same_turn_is_refused() {
        let finish = slot();
        let registry = scripted_registry(vec![
            edit_tool(vec![ok_outcome(json!({"changed": true})), failed_edit()]),
            finish_tool(&finish),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            multi_call_response(vec![("edit_file", edit_args()), ("finish", json!({}))]),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
        assert_eq!(finish_results(&run), vec![false, true]);
    }

    #[tokio::test]
    async fn a_later_successful_edit_clears_the_failed_edit_state() {
        let finish = slot();
        let registry = scripted_registry(vec![
            edit_tool(vec![failed_edit(), ok_outcome(json!({"changed": true}))]),
            finish_tool(&finish),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            tool_call_response("edit_file", edit_args()),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
        assert_eq!(run.iterations, 3);
        assert_eq!(finish_results(&run), vec![true]);
    }

    #[tokio::test]
    async fn a_new_failed_edit_after_a_refusal_earns_another_refusal() {
        let finish = slot();
        let registry = scripted_registry(vec![
            edit_tool(vec![
                ok_outcome(json!({"changed": true})),
                failed_edit(),
                failed_edit(),
            ]),
            finish_tool(&finish),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            tool_call_response("edit_file", edit_args()),
            tool_call_response("finish", json!({})),
            tool_call_response("edit_file", edit_args()),
            tool_call_response("finish", json!({})),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
        assert_eq!(finish_results(&run), vec![false, false, true]);
    }

    #[tokio::test]
    async fn finish_with_no_edit_attempts_is_unaffected() {
        let finish = slot();
        let registry = scripted_registry(vec![read_tool(), finish_tool(&finish)]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({"path": "a"})),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
        assert_eq!(finish_results(&run), vec![true]);
    }

    #[tokio::test]
    async fn a_failed_non_edit_tool_does_not_block_finish() {
        let finish = slot();
        let registry = scripted_registry(vec![
            ScriptedTool::new(
                "read_file",
                EffectClass::None,
                vec![err_outcome(ErrorCode::NotFound, "no such file")],
            ),
            finish_tool(&finish),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({"path": "a"})),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(finish_results(&run), vec![true]);
    }

    #[tokio::test]
    async fn a_cannot_reply_blocks_with_the_reason() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = MockProvider::new(vec![plain_response("CANNOT: no such crate")]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        assert_eq!(
            run.outcome,
            LoopOutcome::Blocked("no such crate".to_string())
        );
    }

    #[tokio::test]
    async fn one_nudge_names_the_last_failed_error_code_then_a_second_stop_is_no_progress() {
        let registry = scripted_registry(vec![edit_tool(vec![err_outcome(
            ErrorCode::NoMatch,
            "old text not found",
        )])]);
        let provider = MockProvider::new(vec![
            tool_call_response("edit_file", edit_args()),
            plain_response("I will fix it"),
            plain_response("still thinking"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        assert_eq!(
            run.outcome,
            LoopOutcome::NoProgress {
                last_error: Some(ErrorCode::NoMatch),
                last_message: "old text not found".to_string()
            }
        );
        let nudges: Vec<&str> = run
            .conversation
            .iter()
            .filter(|message| message.role == model::types::MessageRole::User)
            .filter_map(|message| message.content.as_deref())
            .filter(|text| text.contains("no_match"))
            .collect();
        assert_eq!(nudges.len(), 1);
        assert!(nudges[0].contains("finish"));
        assert!(nudges[0].contains("CANNOT:"));
    }

    #[tokio::test]
    async fn a_nudged_model_can_still_finish() {
        let finish = slot();
        let registry = scripted_registry(vec![finish_tool(&finish)]);
        let provider = MockProvider::new(vec![
            plain_response("thinking"),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
    }

    #[tokio::test]
    async fn two_turns_that_both_use_call_0_get_distinct_increasing_seq() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({"path": "a"})),
            tool_call_response("read_file", json!({"path": "b"})),
            plain_response("CANNOT: stop"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        let seqs: Vec<u64> = run.ledger.iter().map(|record| record.seq).collect();
        assert_eq!(seqs, vec![0, 1]);
        assert!(run.ledger.iter().all(|record| record.call_id == "call_0"));
        assert!(run
            .ledger
            .iter()
            .all(|record| record.outcome.as_ref().is_some_and(|outcome| outcome.ok)));
    }

    #[tokio::test]
    async fn seq_continues_across_calls_within_one_turn() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = MockProvider::new(vec![
            multi_call_response(vec![
                ("read_file", json!({"path": "a"})),
                ("read_file", json!({"path": "b"})),
            ]),
            plain_response("CANNOT: stop"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        let seqs: Vec<u64> = run.ledger.iter().map(|record| record.seq).collect();
        assert_eq!(seqs, vec![0, 1]);
    }

    #[tokio::test]
    async fn a_legacy_error_becomes_a_synthesized_outcome_and_compact_json_in_the_ledger() {
        let legacy = ScriptedTool::new(
            "legacy",
            EffectClass::None,
            vec![Err(ToolError::ExecutionFailed {
                message: "boom".to_string(),
            })],
        );
        let registry = scripted_registry(vec![legacy]);
        let provider = MockProvider::new(vec![
            tool_call_response("legacy", json!({})),
            plain_response("CANNOT: x"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        let record = &run.ledger[0];
        let outcome = record.outcome.as_ref().unwrap();
        assert!(!outcome.ok);
        assert_eq!(outcome.error_code, Some(ErrorCode::ExecFailed));
        assert!(!record.result.starts_with("Error:"));
        let parsed: ToolOutcome = serde_json::from_str(&record.result).unwrap();
        assert_eq!(&parsed, outcome);
        assert!(!record.result.contains('\n'));
    }

    #[tokio::test]
    async fn the_model_reads_plain_text_while_the_ledger_keeps_json() {
        let source = "let s = \"a\\n\";\nlet t = 1;";
        let finish = slot();
        let registry = scripted_registry(vec![
            ScriptedTool::new(
                "read_file",
                EffectClass::None,
                vec![ok_outcome(json!({"content": source}))],
            ),
            finish_tool(&finish),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({"path": "a.rs"})),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(provider.clone(), registry, "", finish, limits());

        let run = swe.run("do it").await;

        let sent = &provider.requests()[1].messages;
        let shown = sent.last().unwrap().content.as_deref().unwrap();
        assert!(shown.ends_with(source), "{shown}");
        let stored: ToolOutcome = serde_json::from_str(&run.ledger[0].result).unwrap();
        assert_eq!(stored.data["content"], source);
    }

    #[tokio::test]
    async fn a_legacy_success_keeps_its_raw_json_in_the_ledger() {
        let legacy = ScriptedTool::new(
            "legacy",
            EffectClass::None,
            vec![Ok(json!({"lines": ["x"]}))],
        );
        let registry = scripted_registry(vec![legacy]);
        let provider = MockProvider::new(vec![
            tool_call_response("legacy", json!({})),
            plain_response("CANNOT: x"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        let record = &run.ledger[0];
        assert_eq!(record.result, json!({"lines": ["x"]}).to_string());
        let outcome = record.outcome.as_ref().unwrap();
        assert!(outcome.ok);
        assert_eq!(outcome.data, json!({"lines": ["x"]}));
    }

    #[tokio::test]
    async fn an_unknown_tool_lists_the_sorted_valid_tools_and_is_recorded_as_a_denial() {
        let root = tempfile::tempdir().unwrap();
        let registry = scoped_write_registry(root.path());
        let provider = MockProvider::new(vec![
            tool_call_response("file_manager.write_file", json!({})),
            plain_response("CANNOT: x"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        let outcome = run.ledger[0].outcome.as_ref().unwrap();
        assert_eq!(outcome.error_code, Some(ErrorCode::UnknownTool));
        assert_eq!(
            outcome.hint.as_deref(),
            Some("valid tools: edit_file, write_file")
        );
        assert_eq!(swe.registry().denial_count(), 1);
    }

    #[tokio::test]
    async fn an_unscoped_unknown_tool_is_also_an_unknown_tool_error() {
        let registry = scripted_registry(vec![read_tool(), edit_tool(vec![])]);
        let provider = MockProvider::new(vec![
            tool_call_response("bogus", json!({})),
            plain_response("CANNOT: x"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        let outcome = run.ledger[0].outcome.as_ref().unwrap();
        assert_eq!(outcome.error_code, Some(ErrorCode::UnknownTool));
        assert_eq!(
            outcome.hint.as_deref(),
            Some("valid tools: edit_file, read_file")
        );
    }

    #[tokio::test]
    async fn the_observer_runs_once_per_turn_and_feedback_lands_on_the_last_edit_only() {
        let registry = scripted_registry(vec![edit_tool(vec![
            ok_outcome(json!({"replaced": 1})),
            ok_outcome(json!({"replaced": 2})),
        ])]);
        let observer = ScriptedObserver::new(vec![feedback("build: pass -> fail", false)]);
        let provider = MockProvider::new(vec![
            multi_call_response(vec![
                (
                    "edit_file",
                    json!({"path": "src/a.rs", "old_string": "a", "new_string": "b"}),
                ),
                (
                    "edit_file",
                    json!({"path": "src/b.rs", "old_string": "a", "new_string": "b"}),
                ),
            ]),
            plain_response("CANNOT: x"),
        ]);
        let mut swe =
            SweLoop::new(provider, registry, "", slot(), limits()).with_observer(observer.clone());

        let run = swe.run("do it").await;

        assert_eq!(
            *observer.calls.lock().unwrap(),
            vec![vec!["src/a.rs".to_string(), "src/b.rs".to_string()]]
        );
        let first = run.ledger[0].outcome.as_ref().unwrap();
        let last = run.ledger[1].outcome.as_ref().unwrap();
        assert!(first.data.get("build").is_none());
        assert_eq!(last.data["build"], "build: pass -> fail");
        assert!(run.ledger[1].result.contains("build: pass -> fail"));
    }

    #[tokio::test]
    async fn the_observer_is_not_called_for_failed_edits_or_reads() {
        let registry = scripted_registry(vec![
            edit_tool(vec![err_outcome(ErrorCode::NoMatch, "nope")]),
            read_tool(),
        ]);
        let observer = ScriptedObserver::new(vec![]);
        let provider = MockProvider::new(vec![
            multi_call_response(vec![
                ("edit_file", edit_args()),
                ("read_file", json!({"path": "a"})),
            ]),
            plain_response("CANNOT: x"),
        ]);
        let mut swe =
            SweLoop::new(provider, registry, "", slot(), limits()).with_observer(observer.clone());

        swe.run("do it").await;

        assert!(observer.calls.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_model_call_ends_inactive_at_the_window() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = DelayedProvider::new(
            Duration::from_secs(86_400),
            vec![plain_response("never arrives")],
        );
        let window = Duration::from_secs(100);
        let mut swe = SweLoop::new(
            provider,
            registry,
            "",
            slot(),
            LoopLimits {
                max_iterations: 5,
                max_context_chars: DEFAULT_CONTEXT_CHARS,
                max_inactivity: Some(window),
                max_wall_clock: None,
            },
        );

        let run = swe.run("do it").await;

        match run.outcome {
            LoopOutcome::Inactive { elapsed, window: w } => {
                assert_eq!(w, window);
                assert!(elapsed >= window);
                assert!(elapsed < window + Duration::from_secs(5));
            }
            other => panic!("expected inactive, got {other:?}"),
        }
    }

    fn windowed(window: u64) -> LoopLimits {
        LoopLimits {
            max_iterations: 20,
            max_context_chars: DEFAULT_CONTEXT_CHARS,
            max_inactivity: Some(Duration::from_secs(window)),
            max_wall_clock: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reads_never_reset_the_inactivity_clock() {
        let finish = slot();
        let registry = scripted_registry(vec![read_tool(), finish_tool(&finish)]);
        let provider = DelayedProvider::new(
            Duration::from_secs(60),
            vec![
                tool_call_response("read_file", json!({"path": "a"})),
                tool_call_response("finish", json!({})),
            ],
        );
        let mut swe = SweLoop::new(provider, registry, "", finish, windowed(100));

        let run = swe.run("do it").await;

        assert!(matches!(run.outcome, LoopOutcome::Inactive { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_edit_does_not_reset_the_inactivity_clock() {
        let finish = slot();
        let registry = scripted_registry(vec![
            edit_tool(vec![err_outcome(ErrorCode::NoMatch, "nope")]),
            finish_tool(&finish),
        ]);
        let provider = DelayedProvider::new(
            Duration::from_secs(60),
            vec![
                tool_call_response("edit_file", edit_args()),
                tool_call_response("finish", json!({})),
            ],
        );
        let mut swe = SweLoop::new(provider, registry, "", finish, windowed(100));

        let run = swe.run("do it").await;

        assert!(matches!(run.outcome, LoopOutcome::Inactive { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn a_successful_content_changing_edit_resets_the_inactivity_clock() {
        let finish = slot();
        let registry = scripted_registry(vec![
            edit_tool(vec![ok_outcome(json!({"replaced": 1}))]),
            finish_tool(&finish),
        ]);
        let provider = DelayedProvider::new(
            Duration::from_secs(60),
            vec![
                tool_call_response("edit_file", edit_args()),
                tool_call_response("finish", json!({})),
            ],
        );
        let mut swe = SweLoop::new(provider, registry, "", finish, windowed(100));

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_no_change_edit_does_not_reset_but_an_improved_build_does() {
        let unchanged = || ok_outcome(json!({"changed": false}));

        let finish = slot();
        let registry = scripted_registry(vec![edit_tool(vec![unchanged()]), finish_tool(&finish)]);
        let provider = DelayedProvider::new(
            Duration::from_secs(60),
            vec![
                tool_call_response("edit_file", edit_args()),
                tool_call_response("finish", json!({})),
            ],
        );
        let mut swe = SweLoop::new(provider, registry, "", finish, windowed(100));
        let without = swe.run("do it").await;
        assert!(matches!(without.outcome, LoopOutcome::Inactive { .. }));

        let finish = slot();
        let registry = scripted_registry(vec![edit_tool(vec![unchanged()]), finish_tool(&finish)]);
        let provider = DelayedProvider::new(
            Duration::from_secs(60),
            vec![
                tool_call_response("edit_file", edit_args()),
                tool_call_response("finish", json!({})),
            ],
        );
        let observer = ScriptedObserver::new(vec![feedback("build: fail -> pass", true)]);
        let mut swe =
            SweLoop::new(provider, registry, "", finish, windowed(100)).with_observer(observer);
        let with = swe.run("do it").await;
        assert_eq!(with.outcome, LoopOutcome::Completed(claim()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_window_never_expires() {
        let finish = slot();
        let registry = scripted_registry(vec![finish_tool(&finish)]);
        let provider = DelayedProvider::new(
            Duration::from_secs(1_000_000),
            vec![tool_call_response("finish", json!({}))],
        );
        let mut swe = SweLoop::new(provider, registry, "", finish, limits());

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
    }

    #[tokio::test]
    async fn the_system_prompt_and_task_survive_a_huge_tool_result() {
        let finish = slot();
        let registry = scripted_registry(vec![
            ScriptedTool::new(
                "read_file",
                EffectClass::None,
                vec![ok_outcome(json!({"content": "x".repeat(117_000)}))],
            ),
            finish_tool(&finish),
        ]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({"path": "a"})),
            tool_call_response("finish", json!({})),
        ]);
        let mut swe = SweLoop::new(
            provider.clone(),
            registry,
            "SYSTEM RULES",
            finish,
            LoopLimits {
                max_context_chars: 4_000,
                ..limits()
            },
        );

        let run = swe.run("THE TASK").await;

        let sent = &provider.requests()[1].messages;
        assert_eq!(sent[0].content.as_deref(), Some("SYSTEM RULES"));
        assert_eq!(sent[1].content.as_deref(), Some("THE TASK"));
        assert!(crate::agent::context_window::conversation_chars(sent) <= 4_000);
        let recorded = run.conversation[3].content.as_deref().unwrap();
        assert!(recorded.len() > 100_000);
    }

    #[tokio::test]
    async fn max_iterations_ends_the_loop() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({})),
            tool_call_response("read_file", json!({})),
            tool_call_response("read_file", json!({})),
        ]);
        let mut swe = SweLoop::new(
            provider,
            registry,
            "",
            slot(),
            LoopLimits {
                max_iterations: 2,
                max_context_chars: DEFAULT_CONTEXT_CHARS,
                max_inactivity: None,
                max_wall_clock: None,
            },
        );

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::MaxIterations);
        assert_eq!(run.iterations, 2);
    }

    #[tokio::test]
    async fn a_model_failure_ends_the_run_and_keeps_the_ledger() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = MockProvider::new(vec![tool_call_response("read_file", json!({}))]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("x").await;

        match &run.outcome {
            LoopOutcome::ModelFailed { failure, detail } => {
                assert_eq!(*failure, ModelFailure::Other);
                assert!(detail.contains("No more responses"), "{detail}");
            }
            other => panic!("expected a model failure, got {other:?}"),
        }
        assert_eq!(run.ledger.len(), 1);
        assert_eq!(run.iterations, 1);
    }

    #[test]
    fn model_errors_are_classified_for_the_report() {
        let classified = |error: ModelError| classify_model_error(&error);
        let unavailable = |message: &str| ModelError::ServiceUnavailable {
            message: message.to_string(),
        };
        let unknown = |message: &str| ModelError::Unknown {
            message: message.to_string(),
        };

        assert_eq!(
            classified(unavailable("Request timeout")),
            ModelFailure::RequestTimeout
        );
        assert_eq!(
            classified(unavailable("Connection refused")),
            ModelFailure::Unreachable
        );
        assert_eq!(
            classified(ModelError::ModelNotFound { model: "m".into() }),
            ModelFailure::NotFound
        );
        assert_eq!(
            classified(unknown(
                "Ollama API error 404 Not Found: {\"error\":\"model 'x' not found\"}"
            )),
            ModelFailure::NotFound
        );
        assert_eq!(
            classified(ModelError::InvalidConfig {
                message: "bad".into()
            }),
            ModelFailure::Setup
        );
        assert_eq!(classified(unknown("boom")), ModelFailure::Other);
    }

    #[tokio::test(start_paused = true)]
    async fn the_wall_clock_cap_ends_a_run_even_while_edits_keep_succeeding() {
        let registry = scripted_registry(vec![edit_tool(vec![
            ok_outcome(json!({})),
            ok_outcome(json!({})),
            ok_outcome(json!({})),
        ])]);
        let provider = DelayedProvider::new(
            Duration::from_secs(60),
            vec![
                tool_call_response("edit_file", edit_args()),
                tool_call_response("edit_file", edit_args()),
                tool_call_response("edit_file", edit_args()),
            ],
        );
        let cap = Duration::from_secs(150);
        let mut swe = SweLoop::new(
            provider,
            registry,
            "",
            slot(),
            LoopLimits {
                max_wall_clock: Some(cap),
                ..windowed(100)
            },
        );

        let run = swe.run("do it").await;

        match run.outcome {
            LoopOutcome::WallClockExceeded { limit, elapsed } => {
                assert_eq!(limit, cap);
                assert!(elapsed >= cap);
            }
            other => panic!("expected the wall clock, got {other:?}"),
        }
        assert_eq!(run.ledger.len(), 2);
    }

    #[tokio::test]
    async fn requests_extend_each_other_until_a_rare_compaction() {
        let registry = scripted_registry(vec![ScriptedTool::new(
            "read_file",
            EffectClass::None,
            (0..20)
                .map(|_| ok_outcome(json!({"content": "x".repeat(1_000)})))
                .collect(),
        )]);
        let mut responses: Vec<_> = (0..20)
            .map(|_| tool_call_response("read_file", json!({})))
            .collect();
        responses.push(plain_response("CANNOT: done looking"));
        let provider = MockProvider::new(responses);
        let sink = CollectingSink::default();
        let mut swe = SweLoop::new(
            provider.clone(),
            registry,
            "SYSTEM RULES",
            slot(),
            LoopLimits {
                max_iterations: 40,
                max_context_chars: 12_000,
                ..limits()
            },
        )
        .with_transcript(Arc::new(sink.clone()));

        swe.run("THE TASK").await;

        let requests: Vec<Vec<String>> = provider
            .requests()
            .iter()
            .map(|request| {
                request
                    .messages
                    .iter()
                    .map(|message| serde_json::to_string(message).unwrap())
                    .collect()
            })
            .collect();
        let rewritten = requests
            .windows(2)
            .filter(|pair| !pair[1].starts_with(&pair[0]))
            .count();
        let compactions = sink.named("compaction").len();
        assert!(compactions >= 1);
        assert!(compactions <= 3, "{compactions} compactions");
        assert_eq!(rewritten, compactions);
        for request in provider.requests() {
            assert!(crate::agent::context_window::conversation_chars(&request.messages) <= 12_000);
            assert_eq!(request.messages[1].content.as_deref(), Some("THE TASK"));
        }
    }

    #[tokio::test]
    async fn the_transcript_records_responses_calls_and_nudges_in_order() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({"path": "a"})),
            plain_response("let me think"),
            plain_response("CANNOT: no"),
        ]);
        let sink = CollectingSink::default();
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits())
            .with_transcript(Arc::new(sink.clone()));

        swe.run("do it").await;

        assert_eq!(
            sink.names(),
            [
                "model_response",
                "tool_call",
                "model_response",
                "nudge",
                "model_response"
            ]
        );
        let call = &sink.named("tool_call")[0];
        assert_eq!(call["name"], "read_file");
        assert_eq!(call["arguments"]["path"], "a");
        assert_eq!(call["iteration"], 1);
        assert_eq!(call["call_seq"], 0);
        assert_eq!(call["ok"], true);
        assert!(call["shown_to_model"].as_str().unwrap().starts_with("ok"));
    }

    struct FlakyProvider {
        failures: Mutex<Vec<ModelError>>,
        inner: Arc<MockProvider>,
    }

    impl FlakyProvider {
        fn new(failures: Vec<ModelError>, responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                failures: Mutex::new(failures),
                inner: MockProvider::new(responses),
            })
        }
    }

    #[async_trait]
    impl ModelProvider for FlakyProvider {
        async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
            let failure = {
                let mut failures = self.failures.lock().unwrap();
                (!failures.is_empty()).then(|| failures.remove(0))
            };
            match failure {
                Some(error) => Err(error),
                None => self.inner.chat(request).await,
            }
        }

        async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn health_check(&self) -> ModelResult<()> {
            Ok(())
        }

        fn provider_name(&self) -> &'static str {
            "flaky"
        }
    }

    fn server_error() -> ModelError {
        ModelError::Unknown {
            message: "Ollama API error 503: busy".to_string(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transient_model_failures_are_retried_without_costing_a_turn() {
        let provider = FlakyProvider::new(
            vec![
                server_error(),
                ModelError::ServiceUnavailable {
                    message: "Connection reset".to_string(),
                },
                server_error(),
            ],
            vec![plain_response("CANNOT: x")],
        );
        let sink = CollectingSink::default();
        let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits())
            .with_model_retries(3)
            .with_transcript(Arc::new(sink.clone()));

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Blocked("x".to_string()));
        assert_eq!(run.iterations, 1);
        let retries = sink.named("model_retry");
        assert_eq!(retries.len(), 3);
        assert_eq!(retries[2]["attempt"], 3);
        assert!(retries[0]["error"].as_str().unwrap().contains("503"));
    }

    #[tokio::test(start_paused = true)]
    async fn retries_are_bounded() {
        let provider = FlakyProvider::new(
            (0..5).map(|_| server_error()).collect(),
            vec![plain_response("CANNOT: x")],
        );
        let sink = CollectingSink::default();
        let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits())
            .with_model_retries(3)
            .with_transcript(Arc::new(sink.clone()));

        let run = swe.run("do it").await;

        assert!(matches!(run.outcome, LoopOutcome::ModelFailed { .. }));
        assert_eq!(sink.named("model_retry").len(), 3);
    }

    #[tokio::test]
    async fn timeouts_missing_models_and_bad_settings_are_not_retried() {
        for error in [
            ModelError::ServiceUnavailable {
                message: "Request timeout".to_string(),
            },
            ModelError::ModelNotFound { model: "m".into() },
            ModelError::InvalidConfig {
                message: "bad".into(),
            },
        ] {
            let provider = FlakyProvider::new(vec![error], vec![plain_response("CANNOT: x")]);
            let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits())
                .with_model_retries(3);

            let run = swe.run("do it").await;

            assert!(matches!(run.outcome, LoopOutcome::ModelFailed { .. }));
        }
    }

    fn refused() -> ModelError {
        ModelError::ServiceUnavailable {
            message: "Connection refused".to_string(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_model_outage_of_several_minutes_is_waited_out() {
        let provider = FlakyProvider::new(
            (0..9).map(|_| refused()).collect(),
            vec![plain_response("CANNOT: x")],
        );
        let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits())
            .with_model_retries(3)
            .with_connection_retries(10);
        let started = tokio::time::Instant::now();

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Blocked("x".to_string()));
        assert!(started.elapsed() >= Duration::from_secs(300));
        assert!(started.elapsed() <= Duration::from_secs(900));
    }

    #[tokio::test(start_paused = true)]
    async fn connection_retries_are_bounded_and_separate_from_other_retries() {
        let provider = FlakyProvider::new(
            (0..20).map(|_| refused()).collect(),
            vec![plain_response("CANNOT: x")],
        );
        let sink = CollectingSink::default();
        let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits())
            .with_model_retries(3)
            .with_connection_retries(10)
            .with_transcript(Arc::new(sink.clone()));

        let run = swe.run("do it").await;

        assert!(matches!(
            run.outcome,
            LoopOutcome::ModelFailed {
                failure: ModelFailure::Unreachable,
                ..
            }
        ));
        assert_eq!(sink.named("model_retry").len(), 10);
    }

    fn cut_off(content: &str) -> ChatResponse {
        let mut response = plain_response(content);
        response.choices[0].finish_reason = Some(FinishReason::Length);
        response
    }

    #[tokio::test]
    async fn cut_off_and_empty_replies_get_their_own_nudge_and_do_not_end_the_run() {
        let finish = slot();
        let registry = scripted_registry(vec![finish_tool(&finish)]);
        let provider = MockProvider::new(vec![
            cut_off("I will now explain at length that"),
            plain_response(""),
            cut_off(""),
            plain_response("thinking about it"),
            tool_call_response("finish", json!({})),
        ]);
        let sink = CollectingSink::default();
        let mut swe = SweLoop::new(provider, registry, "", finish, limits())
            .with_transcript(Arc::new(sink.clone()));

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Completed(claim()));
        let truncated = sink.named("truncated_reply");
        assert_eq!(truncated.len(), 3);
        assert_eq!(truncated[0]["reason"], "length");
        assert_eq!(truncated[1]["reason"], "empty");
        assert_eq!(truncated[2]["consecutive"], 3);
        let nudges = sink.named("nudge");
        assert!(nudges[0]["text"].as_str().unwrap().contains("cut off"));
        assert_eq!(nudges.len(), 4);
    }

    #[tokio::test]
    async fn five_cut_off_replies_in_a_row_end_the_run_saying_so() {
        let provider = MockProvider::new((0..6).map(|_| plain_response("")).collect());
        let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits());

        let run = swe.run("do it").await;

        match run.outcome {
            LoopOutcome::NoProgress { last_message, .. } => {
                assert!(last_message.contains("cut off or empty"), "{last_message}")
            }
            other => panic!("expected no progress, got {other:?}"),
        }
        assert_eq!(run.iterations, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn an_interrupt_ends_the_run_during_a_model_call_and_keeps_the_ledger() {
        let registry = scripted_registry(vec![read_tool()]);
        let provider = DelayedProvider::new(
            Duration::from_secs(600),
            vec![tool_call_response("read_file", json!({}))],
        );
        let (send, receive) = tokio::sync::watch::channel(None);
        let mut swe =
            SweLoop::new(provider, registry, "", slot(), limits()).with_interrupt(receive);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(900)).await;
            send.send(Some("SIGTERM".to_string())).unwrap();
            std::future::pending::<()>().await;
        });

        let run = swe.run("do it").await;

        assert_eq!(
            run.outcome,
            LoopOutcome::Interrupted {
                signal: "SIGTERM".to_string()
            }
        );
        assert_eq!(run.ledger.len(), 1);
    }

    #[tokio::test]
    async fn long_error_text_is_cut_before_it_reaches_the_model_or_ledger() {
        let registry = scripted_registry(vec![ScriptedTool::new(
            "read_file",
            EffectClass::None,
            vec![err_outcome(ErrorCode::NotFound, &"p".repeat(60_000))],
        )]);
        let provider = MockProvider::new(vec![
            tool_call_response("read_file", json!({})),
            tool_call_response(&"u".repeat(60_000), json!({})),
            plain_response("CANNOT: x"),
        ]);
        let mut swe = SweLoop::new(provider, registry, "", slot(), limits());

        let run = swe.run("do it").await;

        for record in &run.ledger {
            let message = &record.outcome.as_ref().unwrap().message;
            assert!(message.chars().count() <= 600, "{}", message.len());
        }
        for message in &run.conversation {
            if message.role == model::types::MessageRole::Tool {
                assert!(message.content.as_ref().unwrap().len() < 2_000);
            }
        }
    }

    #[derive(Clone, Default)]
    struct CollectingSink(Arc<Mutex<Vec<(String, Value)>>>);

    impl TranscriptSink for CollectingSink {
        fn record(&self, event: &str, data: Value) {
            self.0.lock().unwrap().push((event.to_string(), data));
        }
    }

    impl CollectingSink {
        fn names(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().map(|e| e.0.clone()).collect()
        }

        fn named(&self, name: &str) -> Vec<Value> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.0 == name)
                .map(|e| e.1.clone())
                .collect()
        }
    }

    #[test]
    fn resolve_inactivity_defaults_to_the_card_default() {
        assert_eq!(
            resolve_inactivity(None, None, None),
            Some(Duration::from_secs(2700))
        );
    }

    #[test]
    fn resolve_inactivity_prefers_the_card_over_the_env() {
        assert_eq!(
            resolve_inactivity(Some(600), Some("900"), None),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            resolve_inactivity(None, Some("900"), None),
            Some(Duration::from_secs(900))
        );
    }

    #[test]
    fn resolve_inactivity_ignores_an_out_of_range_env_value_like_the_daemon_does() {
        assert_eq!(
            resolve_inactivity(None, Some("999999"), None),
            Some(Duration::from_secs(2700))
        );
    }

    #[test]
    fn resolve_inactivity_ignores_an_unparseable_env_value() {
        assert_eq!(
            resolve_inactivity(None, Some("soon"), None),
            Some(Duration::from_secs(2700))
        );
    }

    #[test]
    fn resolve_inactivity_zero_disables() {
        assert_eq!(resolve_inactivity(Some(0), None, None), None);
        assert_eq!(resolve_inactivity(None, Some("0"), None), None);
    }

    #[test]
    fn a_task_override_may_only_lower() {
        assert_eq!(
            resolve_inactivity(Some(600), None, Some(60)),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            resolve_inactivity(Some(600), None, Some(6000)),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            resolve_inactivity(Some(600), None, Some(0)),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            resolve_inactivity(Some(0), None, Some(30)),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn the_no_progress_text_names_the_card_field_env_var_and_task_argument() {
        let text = no_progress_classification(Duration::from_secs(2701), Duration::from_secs(2700));

        assert!(text.contains("max_inactivity_secs"));
        assert!(text.contains("NANNA_MAX_INACTIVITY_SECS"));
        assert!(text.contains("assign_task"));
        assert!(text.contains("2701"));
        assert!(text.contains("2700"));
    }

    #[test]
    fn the_default_limits_use_the_documented_iteration_and_context_caps() {
        let limits = LoopLimits::default();
        assert_eq!(limits.max_iterations, DEFAULT_MAX_ITERATIONS);
        assert_eq!(limits.max_context_chars, DEFAULT_CONTEXT_CHARS);
        assert_eq!(limits.max_wall_clock, None);
    }

    #[tokio::test]
    async fn network_errors_are_unreachable_unless_the_request_timed_out() {
        let refused = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            classify_model_error(&ModelError::Network(refused)),
            ModelFailure::Unreachable
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let slow = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap_err();
        assert_eq!(
            classify_model_error(&ModelError::Network(slow)),
            ModelFailure::RequestTimeout
        );
    }

    #[tokio::test]
    async fn an_interrupt_channel_whose_sender_is_gone_does_not_end_the_run() {
        let (tx, rx) = watch::channel(None);
        drop(tx);
        let provider = MockProvider::new(vec![plain_response("CANNOT: x")]);
        let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits())
            .with_interrupt(rx);

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Blocked("x".to_string()));
    }

    #[tokio::test]
    async fn an_interrupt_during_a_slow_model_call_ends_the_run_with_the_signal() {
        let (tx, rx) = watch::channel(None);
        let provider = DelayedProvider::new(
            Duration::from_secs(30),
            vec![plain_response("CANNOT: too late")],
        );
        let mut swe = SweLoop::new(provider, scripted_registry(vec![]), "", slot(), limits())
            .with_interrupt(rx);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tx.send(Some("SIGTERM".to_string())).unwrap();
        });

        let run = swe.run("do it").await;

        assert_eq!(
            run.outcome,
            LoopOutcome::Interrupted {
                signal: "SIGTERM".to_string()
            }
        );
    }

    #[test]
    fn build_feedback_is_attached_beside_whatever_data_the_outcome_carried() {
        let mut empty = ToolOutcome::success(Value::Null);
        attach_build_feedback(&mut empty, "ok");
        assert_eq!(empty.data, json!({"build": "ok"}));

        let mut object = ToolOutcome::success(json!({"a": 1}));
        attach_build_feedback(&mut object, "ok");
        assert_eq!(object.data, json!({"a": 1, "build": "ok"}));

        let mut scalar = ToolOutcome::success(json!(7));
        attach_build_feedback(&mut scalar, "ok");
        assert_eq!(scalar.data, json!({"result": 7, "build": "ok"}));
    }

    #[tokio::test]
    async fn token_usage_is_summed_over_turns_and_an_empty_choice_list_is_a_model_error() {
        let usage = |tokens: u32| Usage {
            prompt_tokens: tokens,
            completion_tokens: 1,
            total_tokens: tokens + 1,
        };
        let mut first = plain_response("thinking");
        first.usage = Some(usage(10));
        let mut second = plain_response("CANNOT: x");
        second.usage = Some(usage(20));
        let mut swe = SweLoop::new(
            MockProvider::new(vec![first, second]),
            scripted_registry(vec![]),
            "",
            slot(),
            limits(),
        );

        let run = swe.run("do it").await;

        assert_eq!(run.outcome, LoopOutcome::Blocked("x".to_string()));
        let total = run.usage.unwrap();
        assert_eq!(total.prompt_tokens, 30);
        assert_eq!(total.completion_tokens, 2);
        assert_eq!(total.total_tokens, 32);

        let empty = ChatResponse {
            choices: vec![],
            usage: Some(usage(5)),
        };
        let mut swe = SweLoop::new(
            MockProvider::new(vec![empty]),
            scripted_registry(vec![]),
            "",
            slot(),
            limits(),
        );
        let run = swe.run("do it").await;
        assert!(matches!(
            run.outcome,
            LoopOutcome::ModelFailed {
                failure: ModelFailure::Other,
                ..
            }
        ));
        assert_eq!(run.usage.unwrap().prompt_tokens, 5);
    }

    #[tokio::test]
    async fn the_wall_clock_also_ends_a_run_that_is_waiting_to_retry_the_model() {
        let provider = FlakyProvider::new(vec![server_error()], vec![plain_response("CANNOT: x")]);
        let mut swe = SweLoop::new(
            provider,
            scripted_registry(vec![]),
            "",
            slot(),
            LoopLimits {
                max_wall_clock: Some(Duration::from_millis(100)),
                ..limits()
            },
        )
        .with_model_retries(3);

        let run = swe.run("do it").await;

        assert!(matches!(run.outcome, LoopOutcome::WallClockExceeded { .. }));
    }

    #[tokio::test]
    async fn an_escalated_call_ends_the_run_naming_the_tool() {
        let push = ScriptedTool::new(
            "push",
            EffectClass::Workspace,
            vec![Err(ToolError::ActionDenied(
                crate::action_auditor::ActionDenied::Escalate { reasons: vec![] },
            ))],
        );
        let provider = MockProvider::new(vec![tool_call_response("push", json!({}))]);
        let mut swe = SweLoop::new(
            provider,
            scripted_registry(vec![push]),
            "",
            slot(),
            limits(),
        );

        let run = swe.run("do it").await;

        assert_eq!(
            run.outcome,
            LoopOutcome::Escalated {
                tool: "push".to_string()
            }
        );
    }

    struct SlowTool;

    #[async_trait]
    impl crate::tools::Tool for SlowTool {
        fn definition(&self) -> model::types::ToolDefinition {
            model::types::ToolDefinition {
                function: model::types::FunctionDefinition {
                    name: "slow".to_string(),
                    description: "never finishes".to_string(),
                    raw_parameters: Some(json!({"type": "object"})),
                    parameters: model::types::JsonSchema {
                        schema_type: model::types::SchemaType::Object,
                        properties: None,
                        required: None,
                    },
                },
            }
        }

        async fn execute(&self, _args: Value) -> crate::tools::ToolResult<Value> {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(json!({"ok": true}))
        }

        fn name(&self) -> &str {
            "slow"
        }

        fn effect_class(&self) -> EffectClass {
            EffectClass::None
        }
    }

    #[tokio::test]
    async fn the_wall_clock_ends_a_run_stuck_in_a_tool_call() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(SlowTool));
        let provider = MockProvider::new(vec![tool_call_response("slow", json!({}))]);
        let mut swe = SweLoop::new(
            provider,
            registry,
            "",
            slot(),
            LoopLimits {
                max_wall_clock: Some(Duration::from_millis(100)),
                ..limits()
            },
        );

        let run = swe.run("do it").await;

        assert!(matches!(run.outcome, LoopOutcome::WallClockExceeded { .. }));
    }

    struct SlowObserver;

    #[async_trait]
    impl EditObserver for SlowObserver {
        async fn after_edits(&self, _touched: &[String]) -> Option<EditFeedback> {
            tokio::time::sleep(Duration::from_secs(60)).await;
            None
        }
    }

    #[tokio::test]
    async fn the_wall_clock_ends_a_run_stuck_in_the_edit_observer() {
        let registry = scripted_registry(vec![edit_tool(vec![ok_outcome(json!({}))])]);
        let provider = MockProvider::new(vec![tool_call_response("edit_file", edit_args())]);
        let mut swe = SweLoop::new(
            provider,
            registry,
            "",
            slot(),
            LoopLimits {
                max_wall_clock: Some(Duration::from_millis(200)),
                ..limits()
            },
        )
        .with_observer(Arc::new(SlowObserver));

        let run = swe.run("do it").await;

        assert!(matches!(run.outcome, LoopOutcome::WallClockExceeded { .. }));
    }
}
