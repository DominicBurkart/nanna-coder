//! State machine and aggregation for the SWE-bench Lite scoring loop.
//!
//! The `harness-score` binary uses these helpers to persist per-instance
//! state across runs (so a 300-instance run can be done across multiple
//! sittings) and to aggregate verdicts into a single JSON line appended to
//! `evals/scorecards/index.jsonl`.
//!
//! Pure logic only: filesystem I/O is delegated to the binary so the
//! state-machine transitions can be unit-tested against in-memory values.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::agent::eval_case::EvalCase;
use crate::eval::runner::AgentStop;
use crate::eval::swebench::{adapt_to_eval_case, SWEBenchTask};
use crate::eval::swebench_verify::InstanceVerdict;

/// Schema version for [`InstanceState`] state files. Bump on any breaking
/// change to the on-disk per-instance JSON.
pub const INSTANCE_STATE_SCHEMA_VERSION: u32 = 2;

/// Schema version for [`Scorecard`] rows in `evals/scorecards/index.jsonl`.
///
/// v2 (2026-05) introduced [`ScorecardCategory`], `orchestrator_model`, and
/// `worker_model` so that nanna-solo, claude-solo, and the two MCP-delegated
/// claude variants can coexist as distinct rows in the same metric file.
pub const SCORECARD_SCHEMA_VERSION: u32 = 2;

/// Discriminator that names which evaluation track a [`Scorecard`] row
/// belongs to.
///
/// Each variant corresponds to one of the four categories the repo records
/// SWE-bench Lite scores against:
///
/// - `nanna_solo`: nanna's agent loop driving a local Ollama model.
/// - `claude_solo`: Claude as the agent loop, no delegation.
/// - `claude_mcp_claude`: Claude orchestrator delegating subtasks to a
///   Claude worker via nanna's MCP interface.
/// - `claude_mcp_nanna_gemma4`: Claude orchestrator delegating subtasks to
///   a gemma4-backed nanna worker via the same MCP interface.
///
/// Serialised as the snake_case form of the variant. Unknown strings are
/// rejected at parse time — a typo in `--category` is a hard error rather
/// than a silently-accepted new category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScorecardCategory {
    NannaSolo,
    ClaudeSolo,
    ClaudeMcpClaude,
    ClaudeMcpNannaGemma4,
}

impl ScorecardCategory {
    /// All variants in declaration order.
    pub const ALL: [ScorecardCategory; 4] = [
        ScorecardCategory::NannaSolo,
        ScorecardCategory::ClaudeSolo,
        ScorecardCategory::ClaudeMcpClaude,
        ScorecardCategory::ClaudeMcpNannaGemma4,
    ];

    /// Stable snake_case label that matches the JSON serialisation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NannaSolo => "nanna_solo",
            Self::ClaudeSolo => "claude_solo",
            Self::ClaudeMcpClaude => "claude_mcp_claude",
            Self::ClaudeMcpNannaGemma4 => "claude_mcp_nanna_gemma4",
        }
    }
}

impl fmt::Display for ScorecardCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ScorecardCategory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "nanna_solo" => Ok(Self::NannaSolo),
            "claude_solo" => Ok(Self::ClaudeSolo),
            "claude_mcp_claude" => Ok(Self::ClaudeMcpClaude),
            "claude_mcp_nanna_gemma4" => Ok(Self::ClaudeMcpNannaGemma4),
            other => Err(format!(
                "unknown scorecard category {other:?}; expected one of {}",
                Self::ALL
                    .iter()
                    .map(|c| c.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

/// Status field of a single instance's state file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceStatus {
    /// The agent attempted the instance and its diff was captured. Awaiting
    /// batch verify.
    CompletedDiff,
    InfraFailure,
    /// Diff was passed to the upstream harness and a verdict was returned.
    Verified,
}

impl InstanceStatus {
    /// `true` when re-running the bin with the same state-dir should skip
    /// this instance. `InfraFailure` is the only status that is retried.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::CompletedDiff | Self::Verified)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalReason {
    AgentFinished,
    IterationLimit,
    ActionEscalated,
    Timeout,
    InfraFailure,
    AttemptsExhausted,
    NotAttempted,
    UnreadableState,
    Blocked,
    NoProgress,
    InactivityTimeout,
    WallClockExceeded,
    Interrupted,
}

impl From<AgentStop> for TerminalReason {
    fn from(stop: AgentStop) -> Self {
        match stop {
            AgentStop::Finished => Self::AgentFinished,
            AgentStop::IterationLimit => Self::IterationLimit,
            AgentStop::ActionEscalated => Self::ActionEscalated,
            AgentStop::TimedOut => Self::Timeout,
            AgentStop::Failed => Self::InfraFailure,
            AgentStop::Blocked => Self::Blocked,
            AgentStop::NoProgress => Self::NoProgress,
            AgentStop::InactivityTimeout => Self::InactivityTimeout,
            AgentStop::WallClockExceeded => Self::WallClockExceeded,
            AgentStop::Interrupted => Self::Interrupted,
        }
    }
}

/// Per-instance metrics captured from the agent loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AgentMetrics {
    pub iterations: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub wall_secs: u64,
}

/// Verdict shape persisted alongside per-instance state. Mirrors
/// [`InstanceVerdict`] but is owned and serialisable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredVerdict {
    pub resolved: bool,
    pub error: Option<String>,
}

impl From<&InstanceVerdict> for StoredVerdict {
    fn from(v: &InstanceVerdict) -> Self {
        Self {
            resolved: v.resolved,
            error: v.error.clone(),
        }
    }
}

/// One per-instance state file, written to
/// `<state-dir>/state/<instance_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceState {
    pub schema_version: u32,
    pub instance_id: String,
    pub status: InstanceStatus,
    pub terminal_reason: TerminalReason,
    pub diff_path: Option<String>,
    pub agent_metrics: AgentMetrics,
    pub verdict: Option<StoredVerdict>,
    /// Free-form error description for `infra_failure`.
    pub error: Option<String>,
    #[serde(default)]
    pub agent_attempts: u32,
    #[serde(default)]
    pub infra_failures: u32,
}

impl InstanceState {
    pub fn completed_diff(
        instance_id: impl Into<String>,
        diff_path: impl Into<String>,
        agent_metrics: AgentMetrics,
    ) -> Self {
        Self {
            schema_version: INSTANCE_STATE_SCHEMA_VERSION,
            instance_id: instance_id.into(),
            status: InstanceStatus::CompletedDiff,
            terminal_reason: TerminalReason::AgentFinished,
            diff_path: Some(diff_path.into()),
            agent_metrics,
            verdict: None,
            error: None,
            agent_attempts: 0,
            infra_failures: 0,
        }
    }

    pub fn infra_failure(
        instance_id: impl Into<String>,
        agent_metrics: AgentMetrics,
        error: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: INSTANCE_STATE_SCHEMA_VERSION,
            instance_id: instance_id.into(),
            status: InstanceStatus::InfraFailure,
            terminal_reason: TerminalReason::InfraFailure,
            diff_path: None,
            agent_metrics,
            verdict: None,
            error: Some(error.into()),
            agent_attempts: 0,
            infra_failures: 0,
        }
    }

    pub fn with_terminal_reason(mut self, reason: TerminalReason) -> Self {
        self.terminal_reason = reason;
        self
    }

    pub fn with_verdict(mut self, verdict: StoredVerdict) -> Self {
        self.status = InstanceStatus::Verified;
        self.verdict = Some(verdict);
        self
    }
}

/// One row of `evals/scorecards/index.jsonl`. The git history of that
/// file is the time-series metric.
///
/// Schema v2 (2026-05) added `category`, `orchestrator_model`, and
/// `worker_model` so that the four eval tracks (nanna-solo, claude-solo,
/// and the two MCP-delegated claude variants) can coexist in the same
/// JSONL without colliding on `(model, dataset, date)`.
///
/// `model` is retained as a duplicate of `orchestrator_model` so external
/// consumers reading older code paths still see the field they expect; new
/// code should read `orchestrator_model`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scorecard {
    pub schema_version: u32,
    /// UTC ISO 8601, second precision.
    pub date: String,
    pub commit: String,
    pub branch: Option<String>,
    pub pr: Option<u64>,
    /// Eval-track discriminator. Required since schema v2.
    pub category: ScorecardCategory,
    /// Foundational model driving the agent loop / orchestrator.
    /// Required since schema v2.
    pub orchestrator_model: String,
    /// Worker-side model when an MCP-delegated track is being scored.
    /// `None` for solo tracks.
    pub worker_model: Option<String>,
    /// Duplicate of `orchestrator_model`, retained for compatibility with
    /// readers built against schema v1.
    pub model: String,
    pub dataset: String,
    pub instances_total: usize,
    pub instances_attempted: usize,
    pub instances_resolved: usize,
    #[serde(default)]
    pub instances_missing: usize,
    #[serde(default)]
    pub instances_infra_failed: usize,
    #[serde(default)]
    pub instances_unverified: usize,
    #[serde(default)]
    pub instances_retried: usize,
    #[serde(default)]
    pub instances_exhausted: usize,
    pub score_pct: f64,
    pub is_complete: bool,
    pub state_dir: String,
}

/// Aggregate per-instance state files into a single [`Scorecard`].
///
/// `instances_total` is the dataset's full instance count (e.g. 300 for
/// SWE-bench Lite); `instances_attempted` counts the supplied states that
/// are not infrastructure failures. `score_pct` is
/// `100 * resolved / instances_total`, *not*
/// `100 * resolved / attempted` — leaderboard parity requires the full
/// denominator regardless of how many we got around to running.
pub fn aggregate_scorecard(
    states: &[InstanceState],
    instances_total: usize,
    metadata: ScorecardMetadata<'_>,
) -> Scorecard {
    let with_status = |status| states.iter().filter(|s| s.status == status).count();
    let infra_failed = with_status(InstanceStatus::InfraFailure);
    let unverified = with_status(InstanceStatus::CompletedDiff);
    let attempted = states.len() - infra_failed;
    let resolved = states
        .iter()
        .filter(|s| {
            matches!(s.status, InstanceStatus::Verified)
                && s.verdict.as_ref().is_some_and(|v| v.resolved)
        })
        .count();
    let score_pct = if instances_total == 0 {
        0.0
    } else {
        (resolved as f64) * 100.0 / (instances_total as f64)
    };
    Scorecard {
        schema_version: SCORECARD_SCHEMA_VERSION,
        date: metadata.date.to_string(),
        commit: metadata.commit.to_string(),
        branch: metadata.branch.map(str::to_string),
        pr: metadata.pr,
        category: metadata.category,
        orchestrator_model: metadata.orchestrator_model.to_string(),
        worker_model: metadata.worker_model.map(str::to_string),
        model: metadata.orchestrator_model.to_string(),
        dataset: metadata.dataset.to_string(),
        instances_total,
        instances_attempted: attempted,
        instances_resolved: resolved,
        instances_missing: instances_total.saturating_sub(states.len()),
        instances_infra_failed: infra_failed,
        instances_unverified: unverified,
        instances_retried: states.iter().filter(|s| s.agent_attempts > 1).count(),
        instances_exhausted: states
            .iter()
            .filter(|s| s.terminal_reason == TerminalReason::AttemptsExhausted)
            .count(),
        score_pct,
        is_complete: instances_total > 0
            && states.len() == instances_total
            && states
                .iter()
                .all(|s| matches!(s.status, InstanceStatus::Verified))
            && states
                .iter()
                .any(|s| s.terminal_reason != TerminalReason::AttemptsExhausted),
        state_dir: metadata.state_dir.to_string(),
    }
}

/// Bag of metadata that the binary collects (UTC clock, `git rev-parse`,
/// `--category`/`--orchestrator-model`/`--worker-model` CLI flags) and
/// feeds into [`aggregate_scorecard`].
#[derive(Debug, Clone, Copy)]
pub struct ScorecardMetadata<'a> {
    pub date: &'a str,
    pub commit: &'a str,
    pub branch: Option<&'a str>,
    pub pr: Option<u64>,
    pub category: ScorecardCategory,
    pub orchestrator_model: &'a str,
    pub worker_model: Option<&'a str>,
    pub dataset: &'a str,
    pub state_dir: &'a str,
}

// ---------------------------------------------------------------------------
// State-dir layout + I/O helpers
// ---------------------------------------------------------------------------

/// Directory holding per-instance unified-diff predictions.
pub fn predictions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("predictions")
}

/// Directory holding per-instance state JSON files.
pub fn states_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("state")
}

/// Path to the state file for a single instance.
pub fn state_path(state_dir: &Path, instance_id: &str) -> PathBuf {
    states_dir(state_dir).join(format!("{instance_id}.json"))
}

/// Path to the diff file for a single instance.
pub fn diff_path(state_dir: &Path, instance_id: &str) -> PathBuf {
    predictions_dir(state_dir).join(format!("{instance_id}.diff"))
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("cannot read state file: {0}")]
    Unreadable(#[from] std::io::Error),
    #[error("corrupt state file: {0}")]
    Corrupt(#[from] serde_json::Error),
    #[error("state file has schema_version {0}, expected {INSTANCE_STATE_SCHEMA_VERSION}")]
    SchemaVersion(u64),
}

/// Read and parse a state file. Returns `Ok(None)` only when the file does
/// not exist.
pub fn read_state(path: &Path) -> Result<Option<InstanceState>, StateError> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let value: serde_json::Value = serde_json::from_str(&content)?;
    if let Some(version) = value.get("schema_version").and_then(|v| v.as_u64()) {
        if version != u64::from(INSTANCE_STATE_SCHEMA_VERSION) {
            return Err(StateError::SchemaVersion(version));
        }
    }
    Ok(Some(serde_json::from_value(value)?))
}

pub fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Atomically write a state file under `<state-dir>/state/<instance_id>.json`.
pub fn write_state(state_dir: &Path, state: &InstanceState) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(state).map_err(std::io::Error::other)?;
    write_atomic(&state_path(state_dir, &state.instance_id), json.as_bytes())
}

#[derive(Debug, Default)]
pub struct LoadedStates {
    pub states: Vec<InstanceState>,
    pub unreadable: Vec<(PathBuf, StateError)>,
}

/// Walk `<state-dir>/state/` and parse every `<id>.json`. Files that cannot
/// be used are returned in [`LoadedStates::unreadable`] so one bad file does
/// not prevent the rest of the run from finalising.
pub fn load_all_states(state_dir: &Path) -> std::io::Result<LoadedStates> {
    let dir = states_dir(state_dir);
    let mut out = LoadedStates::default();
    if !dir.is_dir() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match read_state(&path) {
            Ok(Some(s)) => out.states.push(s),
            Ok(None) => {}
            Err(e) => out.unreadable.push((path, e)),
        }
    }
    out.states.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    out.unreadable.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Append a single line to `path`, creating it (and parent dirs) if needed.
/// Used to append a [`Scorecard`] JSON line to `evals/scorecards/index.jsonl`.
pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::fs::OpenOptions;
    use std::io::Write as _;
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

pub fn attempts_exhausted(state: &InstanceState, max_attempts: u32) -> bool {
    state.status == InstanceStatus::InfraFailure && state.agent_attempts >= max_attempts
}

pub fn accept_exhausted(state_dir: &Path, state: InstanceState) -> std::io::Result<InstanceState> {
    let path = diff_path(state_dir, &state.instance_id);
    write_atomic(&path, b"")?;
    let verdict = StoredVerdict {
        resolved: false,
        error: Some(format!(
            "no patch after {} attempts, accepted as unresolved",
            state.agent_attempts
        )),
    };
    Ok(InstanceState {
        diff_path: Some(path.display().to_string()),
        terminal_reason: TerminalReason::AttemptsExhausted,
        ..state.with_verdict(verdict)
    })
}

/// Decide whether an instance should be (re)attempted given the prior
/// state file (or its absence). Returns `true` when the runner should
/// run the agent for this instance; `false` when it should be skipped.
pub fn should_attempt(prior: Option<&InstanceState>, max_attempts: u32) -> bool {
    match prior {
        None => true,
        Some(s) => !s.status.is_terminal() && !attempts_exhausted(s, max_attempts),
    }
}

pub fn fresh_before_retries<T>(
    candidates: impl IntoIterator<Item = (T, Option<InstanceState>)>,
    max_attempts: u32,
) -> Vec<T> {
    let (mut fresh, mut retries) = (Vec::new(), Vec::new());
    for (candidate, prior) in candidates {
        if should_attempt(prior.as_ref(), max_attempts) {
            match prior {
                None => fresh.push(candidate),
                Some(_) => retries.push(candidate),
            }
        }
    }
    fresh.append(&mut retries);
    fresh
}

pub fn eval_case_for(task: &SWEBenchTask, timeout_secs: Option<u64>) -> EvalCase {
    let mut case = adapt_to_eval_case(task);
    if let Some(secs) = timeout_secs {
        case.metadata.timeout_secs = secs;
    }
    case
}

/// Resolve a model name from a CLI flag, then `NANNA_EVAL_MODEL`, then
/// `MODEL`, with a final fallback default. The default mirrors the
/// `harness-eval` binary's resolution order.
pub fn resolve_model(cli: Option<&str>, default: &str) -> String {
    cli.map(str::to_string)
        .or_else(|| std::env::var("NANNA_EVAL_MODEL").ok())
        .or_else(|| std::env::var("MODEL").ok())
        .unwrap_or_else(|| default.to_string())
}

/// Sanitise a model name for use as a path component (matches the upstream
/// SWE-bench harness behaviour — `:` and `/` become `-`).
pub fn sanitize_model_for_path(model: &str) -> String {
    model.replace([':', '/'], "-")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceAccount {
    pub instance_id: String,
    pub state: Option<InstanceState>,
    pub model_patch: String,
    pub terminal_reason: TerminalReason,
    pub detail: Option<String>,
}

pub fn account_for_dataset<'a>(
    state_dir: &Path,
    instance_ids: impl IntoIterator<Item = &'a str>,
    loaded: &LoadedStates,
) -> Vec<InstanceAccount> {
    let states: HashMap<&str, &InstanceState> = loaded
        .states
        .iter()
        .map(|s| (s.instance_id.as_str(), s))
        .collect();
    let unreadable: HashMap<&OsStr, &StateError> = loaded
        .unreadable
        .iter()
        .filter_map(|(path, error)| Some((path.file_stem()?, error)))
        .collect();
    instance_ids
        .into_iter()
        .map(|id| {
            let unusable = |detail: String| InstanceAccount {
                instance_id: id.to_string(),
                state: None,
                model_patch: String::new(),
                terminal_reason: TerminalReason::UnreadableState,
                detail: Some(detail),
            };
            if let Some(error) = unreadable.get(OsStr::new(id)) {
                return unusable(error.to_string());
            }
            let Some(&state) = states.get(id) else {
                return InstanceAccount {
                    terminal_reason: TerminalReason::NotAttempted,
                    detail: None,
                    ..unusable(String::new())
                };
            };
            let model_patch = match (&state.diff_path, state.status) {
                (_, InstanceStatus::InfraFailure) => String::new(),
                (Some(_), _) => {
                    let path = diff_path(state_dir, id);
                    match std::fs::read_to_string(&path) {
                        Ok(patch) => patch,
                        Err(e) => {
                            return unusable(format!("cannot read diff {}: {e}", path.display()))
                        }
                    }
                }
                (None, _) => return unusable("state names no diff file".to_string()),
            };
            InstanceAccount {
                instance_id: id.to_string(),
                state: Some(state.clone()),
                model_patch,
                terminal_reason: state.terminal_reason,
                detail: state.error.clone(),
            }
        })
        .collect()
}

pub fn write_dataset_report(
    state_dir: &Path,
    model_name_or_path: &str,
    accounts: &[InstanceAccount],
) -> std::io::Result<()> {
    let mut predictions = String::new();
    let mut reasons = String::new();
    for account in accounts {
        let has_patch = account.state.as_ref().is_some_and(|state| {
            matches!(
                state.status,
                InstanceStatus::CompletedDiff | InstanceStatus::Verified
            )
        });
        if has_patch {
            let prediction = serde_json::json!({
                "instance_id": account.instance_id,
                "model_name_or_path": model_name_or_path,
                "model_patch": account.model_patch,
            });
            predictions.push_str(&format!("{prediction}\n"));
        }
        let reason = serde_json::json!({
            "instance_id": account.instance_id,
            "terminal_reason": account.terminal_reason,
            "detail": account.detail,
        });
        reasons.push_str(&format!("{reason}\n"));
    }
    write_atomic(&state_dir.join("predictions.jsonl"), predictions.as_bytes())?;
    write_atomic(&state_dir.join("instances.jsonl"), reasons.as_bytes())
}

pub fn verdict_without_evaluator(model_patch: &str) -> Option<StoredVerdict> {
    model_patch.is_empty().then(|| StoredVerdict {
        resolved: false,
        error: Some("empty patch".to_string()),
    })
}

// ---------------------------------------------------------------------------
// Outcome → InstanceState transformation
// ---------------------------------------------------------------------------

/// Lightweight description of what `run_eval` produced, used to decide the
/// next [`InstanceState`] without depending on the full
/// [`crate::eval::runner::EvalRunResult`] type. Lets the transformation be
/// unit-tested without spinning up an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    Attempted {
        patch: String,
        metrics: AgentMetrics,
        reason: TerminalReason,
    },
    AgentFailed {
        patch: String,
        metrics: AgentMetrics,
        error: String,
    },
    InfraFailure(String),
    Broken {
        patch: String,
        metrics: AgentMetrics,
        error: String,
    },
    Interrupted {
        patch: String,
        metrics: AgentMetrics,
        error: String,
    },
}

/// Translate the `Result` returned by `run_eval` into an [`AttemptOutcome`]
/// the state-machine knows how to record. Pure; no I/O.
pub fn outcome_from_run_eval(
    res: Result<crate::eval::runner::EvalRunResult, crate::eval::runner::EvalRunnerError>,
) -> AttemptOutcome {
    use crate::eval::runner::EvalRunnerError;
    match res {
        Ok(r) => {
            let Some(patch) = r.swebench_patch else {
                return AttemptOutcome::InfraFailure(
                    "agent produced no swebench_patch (run_eval skipped swebench branch)"
                        .to_string(),
                );
            };
            let metrics = AgentMetrics {
                iterations: r.iterations,
                prompt_tokens: r.token_usage.prompt_tokens as u64,
                completion_tokens: r.token_usage.completion_tokens as u64,
                wall_secs: 0,
            };
            let stop = r.agent_stop.unwrap_or(AgentStop::Finished);
            if stop == AgentStop::Interrupted {
                return AttemptOutcome::Interrupted {
                    patch,
                    metrics,
                    error: r.failures.first().cloned().unwrap_or_default(),
                };
            }
            let timed_out_empty = stop == AgentStop::TimedOut && patch.is_empty();
            if stop == AgentStop::Failed || timed_out_empty {
                return AttemptOutcome::Broken {
                    patch,
                    metrics,
                    error: r.failures.first().cloned().unwrap_or_default(),
                };
            }
            AttemptOutcome::Attempted {
                patch,
                metrics,
                reason: stop.into(),
            }
        }
        Err(e @ EvalRunnerError::GitDiff(_)) => AttemptOutcome::AgentFailed {
            patch: String::new(),
            metrics: AgentMetrics::default(),
            error: e.to_string(),
        },
        Err(e) => AttemptOutcome::InfraFailure(e.to_string()),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AttemptBudget {
    pub used: u32,
    pub max: u32,
    pub infra: u32,
}

/// Map an [`AttemptOutcome`] to the next state file. Side-effect: writes
/// the diff file under `<state-dir>/predictions/<id>.diff` for an attempt.
pub fn instance_state_from_outcome(
    state_dir: &Path,
    instance_id: &str,
    outcome: AttemptOutcome,
    wall_secs: u64,
    budget: AttemptBudget,
) -> std::io::Result<InstanceState> {
    let timed = |metrics: AgentMetrics| AgentMetrics {
        wall_secs,
        ..metrics
    };
    let complete = |patch: &str, metrics: AgentMetrics| -> std::io::Result<InstanceState> {
        let path = diff_path(state_dir, instance_id);
        write_atomic(&path, patch.as_bytes())?;
        Ok(InstanceState::completed_diff(
            instance_id,
            path.display().to_string(),
            timed(metrics),
        ))
    };
    let keep = |patch: &str| -> std::io::Result<()> {
        if patch.is_empty() {
            return Ok(());
        }
        let attempt = budget.used + budget.infra + 1;
        let kept = predictions_dir(state_dir).join(format!("{instance_id}.attempt-{attempt}.diff"));
        write_atomic(&kept, patch.as_bytes())
    };
    Ok(match outcome {
        AttemptOutcome::Attempted {
            patch,
            metrics,
            reason,
        } => InstanceState {
            agent_attempts: budget.used + 1,
            infra_failures: budget.infra,
            ..complete(&patch, metrics)?.with_terminal_reason(reason)
        },
        AttemptOutcome::AgentFailed {
            patch,
            metrics,
            error,
        } => {
            let attempt = budget.used + 1;
            let exhausted = attempt >= budget.max;
            keep(&patch)?;
            let state = if exhausted && !patch.is_empty() {
                InstanceState {
                    error: Some(error),
                    ..complete(&patch, metrics)?
                }
            } else {
                InstanceState::infra_failure(instance_id, timed(metrics), error)
            };
            let reason = if exhausted {
                TerminalReason::AttemptsExhausted
            } else {
                TerminalReason::InfraFailure
            };
            InstanceState {
                agent_attempts: attempt,
                infra_failures: budget.infra,
                ..state.with_terminal_reason(reason)
            }
        }
        AttemptOutcome::InfraFailure(e) => InstanceState {
            agent_attempts: budget.used,
            infra_failures: budget.infra + 1,
            ..InstanceState::infra_failure(instance_id, timed(AgentMetrics::default()), e)
        },
        AttemptOutcome::Broken {
            patch,
            metrics,
            error,
        } => {
            keep(&patch)?;
            InstanceState {
                agent_attempts: budget.used,
                infra_failures: budget.infra + 1,
                ..InstanceState::infra_failure(instance_id, timed(metrics), error)
            }
        }
        AttemptOutcome::Interrupted {
            patch,
            metrics,
            error,
        } => {
            keep(&patch)?;
            InstanceState {
                agent_attempts: budget.used,
                infra_failures: budget.infra + 1,
                ..InstanceState::infra_failure(instance_id, timed(metrics), error)
                    .with_terminal_reason(TerminalReason::Interrupted)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> ScorecardMetadata<'static> {
        ScorecardMetadata {
            date: "2026-05-08T08:30:00Z",
            commit: "abc1234",
            branch: Some("feat/score"),
            pr: None,
            category: ScorecardCategory::NannaSolo,
            orchestrator_model: "gemma4:e4b",
            worker_model: None,
            dataset: "princeton-nlp/SWE-bench_Lite",
            state_dir: "evals/scorecards/state/local-1",
        }
    }

    const BUDGET: AttemptBudget = AttemptBudget {
        used: 0,
        max: 3,
        infra: 0,
    };

    fn verdict(resolved: bool) -> StoredVerdict {
        StoredVerdict {
            resolved,
            error: None,
        }
    }

    #[test]
    fn aggregate_uses_full_denominator_for_score_pct() {
        let states = vec![
            InstanceState::completed_diff("a", "predictions/a.diff", AgentMetrics::default())
                .with_verdict(verdict(true)),
            InstanceState::completed_diff("b", "predictions/b.diff", AgentMetrics::default())
                .with_verdict(verdict(true)),
            InstanceState::completed_diff("c", "predictions/c.diff", AgentMetrics::default())
                .with_verdict(verdict(false)),
        ];
        let card = aggregate_scorecard(&states, 300, meta());
        assert_eq!(card.instances_attempted, 3);
        assert_eq!(card.instances_resolved, 2);
        assert!((card.score_pct - (200.0 / 300.0)).abs() < 1e-9);
        assert!(!card.is_complete);
    }

    #[test]
    fn aggregate_marks_complete_only_when_all_verified() {
        let states = vec![
            InstanceState::completed_diff("a", "predictions/a.diff", AgentMetrics::default())
                .with_verdict(verdict(true)),
            InstanceState::completed_diff("b", "predictions/b.diff", AgentMetrics::default())
                .with_verdict(verdict(false)),
        ];
        let card = aggregate_scorecard(&states, 2, meta());
        assert!(card.is_complete);
        assert_eq!(card.score_pct, 50.0);
    }

    #[test]
    fn aggregate_does_not_count_non_verified_as_resolved() {
        let states = vec![
            InstanceState::completed_diff("a", "predictions/a.diff", AgentMetrics::default()),
            InstanceState::infra_failure("b", AgentMetrics::default(), "model unreachable"),
            InstanceState::infra_failure("c", AgentMetrics::default(), "fetch failed"),
        ];
        let card = aggregate_scorecard(&states, 3, meta());
        assert_eq!(card.instances_attempted, 1);
        assert_eq!(card.instances_resolved, 0);
        assert!(!card.is_complete);
    }

    #[test]
    fn a_run_made_only_of_accepted_exhaustions_is_never_complete() {
        let dir = tempfile::tempdir().unwrap();
        let accepted = |id: &str| {
            let state = InstanceState::infra_failure(id, AgentMetrics::default(), "capture failed");
            accept_exhausted(dir.path(), state).unwrap()
        };
        let card = aggregate_scorecard(&[accepted("a"), accepted("b")], 2, meta());
        assert!(!card.is_complete);

        let real =
            InstanceState::completed_diff("c", "predictions/c.diff", AgentMetrics::default())
                .with_verdict(verdict(false));
        let card = aggregate_scorecard(&[accepted("a"), real], 2, meta());
        assert!(card.is_complete);
    }

    #[test]
    fn aggregate_zero_total_yields_zero_score() {
        let card = aggregate_scorecard(&[], 0, meta());
        assert_eq!(card.score_pct, 0.0);
        assert!(!card.is_complete);
    }

    #[test]
    fn instance_status_terminal_set() {
        assert!(InstanceStatus::CompletedDiff.is_terminal());
        assert!(InstanceStatus::Verified.is_terminal());
        assert!(!InstanceStatus::InfraFailure.is_terminal());
    }

    #[test]
    fn instance_state_round_trips_through_json() {
        let s = InstanceState::completed_diff(
            "django__django-11099",
            "predictions/django__django-11099.diff",
            AgentMetrics {
                iterations: 7,
                prompt_tokens: 1024,
                completion_tokens: 256,
                wall_secs: 42,
            },
        );
        let json = serde_json::to_string(&s).unwrap();
        let parsed: InstanceState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, s);
    }

    #[test]
    fn scorecard_round_trips_through_json() {
        let states =
            vec![
                InstanceState::completed_diff("a", "predictions/a.diff", AgentMetrics::default())
                    .with_verdict(verdict(true)),
            ];
        let card = aggregate_scorecard(&states, 1, meta());
        let json = serde_json::to_string(&card).unwrap();
        let parsed: Scorecard = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, card);
    }

    #[test]
    fn path_helpers_assemble_state_dir_layout() {
        let root = Path::new("/run/local-1");
        assert_eq!(predictions_dir(root), Path::new("/run/local-1/predictions"));
        assert_eq!(states_dir(root), Path::new("/run/local-1/state"));
        assert_eq!(
            state_path(root, "django__django-11099"),
            Path::new("/run/local-1/state/django__django-11099.json")
        );
        assert_eq!(
            diff_path(root, "django__django-11099"),
            Path::new("/run/local-1/predictions/django__django-11099.diff")
        );
    }

    #[test]
    fn write_state_then_read_state_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let s = InstanceState::completed_diff(
            "x",
            "predictions/x.diff",
            AgentMetrics {
                iterations: 1,
                ..AgentMetrics::default()
            },
        );
        write_state(dir.path(), &s).unwrap();
        let read = read_state(&state_path(dir.path(), "x")).unwrap().unwrap();
        assert_eq!(read, s);
    }

    #[test]
    fn read_state_separates_missing_from_unusable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            read_state(&dir.path().join("nope.json")),
            Ok(None)
        ));
        let garbage = dir.path().join("garbage.json");
        std::fs::write(&garbage, "{not json").unwrap();
        assert!(matches!(read_state(&garbage), Err(StateError::Corrupt(_))));
        std::fs::write(&garbage, "").unwrap();
        assert!(matches!(read_state(&garbage), Err(StateError::Corrupt(_))));
        std::fs::write(
            &garbage,
            r#"{"schema_version":1,"instance_id":"x","status":"agent_error"}"#,
        )
        .unwrap();
        assert!(matches!(
            read_state(&garbage),
            Err(StateError::SchemaVersion(1))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn write_state_replaces_the_file_instead_of_rewriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = InstanceState::infra_failure("x", AgentMetrics::default(), "first");
        write_state(dir.path(), &first).unwrap();
        let old = dir.path().join("old");
        std::fs::hard_link(state_path(dir.path(), "x"), &old).unwrap();

        let second = InstanceState::infra_failure("x", AgentMetrics::default(), "second");
        write_state(dir.path(), &second).unwrap();

        assert_eq!(read_state(&old).unwrap(), Some(first));
        assert_eq!(
            read_state(&state_path(dir.path(), "x")).unwrap(),
            Some(second)
        );
        assert_eq!(
            std::fs::read_dir(states_dir(dir.path())).unwrap().count(),
            1
        );
    }

    #[test]
    fn load_all_states_reports_unparseable_files_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        let s_b = InstanceState::completed_diff("b", "p/b.diff", AgentMetrics::default());
        let s_a = InstanceState::completed_diff("a", "p/a.diff", AgentMetrics::default());
        write_state(dir.path(), &s_b).unwrap();
        write_state(dir.path(), &s_a).unwrap();
        let garbage = states_dir(dir.path()).join("garbage.json");
        std::fs::write(&garbage, "[not valid").unwrap();
        let txt = states_dir(dir.path()).join("readme.txt");
        std::fs::write(&txt, "skipped").unwrap();

        let loaded = load_all_states(dir.path()).unwrap();
        let ids: Vec<_> = loaded.states.iter().map(|s| &s.instance_id).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(loaded.unreadable.len(), 1);
        assert_eq!(loaded.unreadable[0].0, garbage);
    }

    #[test]
    fn load_all_states_returns_empty_when_dir_missing() {
        let dir = tempfile::tempdir().unwrap();
        let states = load_all_states(&dir.path().join("not-a-run")).unwrap();
        assert!(states.states.is_empty() && states.unreadable.is_empty());
    }

    #[test]
    fn append_line_creates_file_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("scorecards/index.jsonl");
        append_line(&p, "{\"a\":1}").unwrap();
        append_line(&p, "{\"b\":2}").unwrap();
        let content = std::fs::read_to_string(&p).unwrap();
        assert_eq!(content, "{\"a\":1}\n{\"b\":2}\n");
    }

    #[test]
    fn should_attempt_skips_attempts_and_retries_infra_failures() {
        assert!(should_attempt(None, 3));
        let s = InstanceState::completed_diff("x", "p", AgentMetrics::default());
        assert!(!should_attempt(Some(&s), 3));
        assert!(!should_attempt(Some(&s.with_verdict(verdict(false))), 3));
        let m = InstanceState::infra_failure("x", AgentMetrics::default(), "boom");
        assert!(should_attempt(Some(&m), 3));
    }

    #[test]
    fn fresh_instances_are_queued_before_retries() {
        let infra = InstanceState::infra_failure("a", AgentMetrics::default(), "boom");
        let done = InstanceState::completed_diff("b", "p", AgentMetrics::default());
        let queue = fresh_before_retries([("a", Some(infra)), ("b", Some(done)), ("c", None)], 3);
        assert_eq!(queue, ["c", "a"]);
    }

    #[test]
    fn eval_case_for_applies_the_configured_budget_in_both_directions() {
        let task: SWEBenchTask = serde_json::from_value(serde_json::json!({
            "instance_id": "o__r-1", "repo": "o/r", "base_commit": "abc", "patch": "",
            "test_patch": "", "problem_statement": "p",
            "FAIL_TO_PASS": [], "PASS_TO_PASS": [],
        }))
        .unwrap();
        assert_eq!(eval_case_for(&task, None).metadata.timeout_secs, 1800);
        assert_eq!(eval_case_for(&task, Some(7200)).metadata.timeout_secs, 7200);
        assert_eq!(eval_case_for(&task, Some(60)).metadata.timeout_secs, 60);
    }

    #[test]
    fn resolve_model_priority_cli_then_env_then_default() {
        // CLI wins.
        let m = resolve_model(Some("from-cli"), "fallback");
        assert_eq!(m, "from-cli");

        // No env vars: default.
        // Save and clear NANNA_EVAL_MODEL / MODEL for the duration of this test.
        let prior_nanna = std::env::var("NANNA_EVAL_MODEL").ok();
        let prior_model = std::env::var("MODEL").ok();
        std::env::remove_var("NANNA_EVAL_MODEL");
        std::env::remove_var("MODEL");
        let m = resolve_model(None, "fallback");
        assert_eq!(m, "fallback");

        std::env::set_var("MODEL", "from-MODEL");
        let m = resolve_model(None, "fallback");
        assert_eq!(m, "from-MODEL");

        std::env::set_var("NANNA_EVAL_MODEL", "from-NANNA");
        let m = resolve_model(None, "fallback");
        assert_eq!(m, "from-NANNA");

        // Restore.
        std::env::remove_var("NANNA_EVAL_MODEL");
        std::env::remove_var("MODEL");
        if let Some(v) = prior_nanna {
            std::env::set_var("NANNA_EVAL_MODEL", v);
        }
        if let Some(v) = prior_model {
            std::env::set_var("MODEL", v);
        }
    }

    #[test]
    fn sanitize_model_for_path_replaces_colons_and_slashes() {
        assert_eq!(sanitize_model_for_path("gemma4:e4b"), "gemma4-e4b");
        assert_eq!(sanitize_model_for_path("org/family:tag"), "org-family-tag");
        assert_eq!(sanitize_model_for_path("plain"), "plain");
    }

    fn run_result(
        swebench_patch: Option<&str>,
        agent_stop: Option<AgentStop>,
    ) -> crate::eval::runner::EvalRunResult {
        use crate::eval::runner::{EvalRunResult, VerificationResult};
        EvalRunResult {
            case_id: "x".to_string(),
            success: false,
            execution_time: std::time::Duration::from_secs(0),
            iterations: 9,
            token_usage: model::types::Usage {
                prompt_tokens: 11,
                completion_tokens: 22,
                total_tokens: 33,
            },
            verification: VerificationResult {
                build_passed: None,
                tests_passed: None,
                files_found: vec![],
                missing_files: vec![],
                symbols_found: vec![],
                missing_symbols: vec![],
            },
            failures: vec![],
            agent_result: None,
            swebench_patch: swebench_patch.map(str::to_string),
            agent_stop,
        }
    }

    #[test]
    fn outcome_with_patch_writes_diff_and_returns_completed_diff() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = AgentMetrics {
            iterations: 7,
            prompt_tokens: 100,
            completion_tokens: 50,
            wall_secs: 0,
        };
        let state = instance_state_from_outcome(
            dir.path(),
            "x",
            AttemptOutcome::Attempted {
                patch: "diff --git a b\n".to_string(),
                metrics,
                reason: TerminalReason::Timeout,
            },
            42,
            BUDGET,
        )
        .unwrap();
        assert_eq!(state.status, InstanceStatus::CompletedDiff);
        assert_eq!(state.terminal_reason, TerminalReason::Timeout);
        assert_eq!(state.agent_metrics.iterations, 7);
        assert_eq!(state.agent_metrics.wall_secs, 42, "wall_secs is overridden");
        let dpath = diff_path(dir.path(), "x");
        assert_eq!(std::fs::read_to_string(&dpath).unwrap(), "diff --git a b\n");
    }

    #[test]
    fn outcome_infra_failure_records_the_reason_and_writes_no_diff() {
        let dir = tempfile::tempdir().unwrap();
        let state = instance_state_from_outcome(
            dir.path(),
            "x",
            AttemptOutcome::InfraFailure("model not found".to_string()),
            33,
            BUDGET,
        )
        .unwrap();
        assert_eq!(state.status, InstanceStatus::InfraFailure);
        assert_eq!(state.terminal_reason, TerminalReason::InfraFailure);
        assert_eq!(state.agent_metrics.wall_secs, 33);
        assert_eq!(state.error.as_deref(), Some("model not found"));
        assert!(!diff_path(dir.path(), "x").exists());
    }

    #[test]
    fn outcome_from_run_eval_carries_metrics_and_stop_reason() {
        let o = outcome_from_run_eval(Ok(run_result(
            Some("diff"),
            Some(AgentStop::IterationLimit),
        )));
        match o {
            AttemptOutcome::Attempted {
                patch,
                metrics,
                reason,
            } => {
                assert_eq!(patch, "diff");
                assert_eq!(reason, TerminalReason::IterationLimit);
                assert_eq!(metrics.iterations, 9);
                assert_eq!(metrics.prompt_tokens, 11);
                assert_eq!(metrics.completion_tokens, 22);
            }
            other => panic!("expected Attempted, got {other:?}"),
        }
    }

    #[test]
    fn outcome_from_run_eval_without_a_patch_is_an_infra_failure() {
        assert!(matches!(
            outcome_from_run_eval(Ok(run_result(None, None))),
            AttemptOutcome::InfraFailure(_)
        ));
    }

    #[test]
    fn outcome_from_run_eval_maps_errors_to_infra_failures() {
        use crate::eval::runner::EvalRunnerError;
        let o = outcome_from_run_eval(Err(EvalRunnerError::AgentExit(
            "ollama refused".to_string(),
        )));
        match o {
            AttemptOutcome::InfraFailure(msg) => assert!(msg.contains("ollama refused")),
            other => panic!("expected InfraFailure, got {other:?}"),
        }
    }

    proptest::proptest! {
        #[test]
        fn no_sequence_of_failures_retries_past_the_cap(
            outcomes in proptest::collection::vec((0u8..3, proptest::bool::ANY), 1..12),
            max in 1u32..5,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let mut prior: Option<InstanceState> = None;
            let mut agent_runs = 0u32;
            for (kind, edited) in outcomes {
                if !should_attempt(prior.as_ref(), max) {
                    break;
                }
                let patch = if edited { "diff\n" } else { "" }.to_string();
                let outcome = match kind {
                    0 => AttemptOutcome::InfraFailure("env".to_string()),
                    1 => AttemptOutcome::AgentFailed {
                        patch,
                        metrics: AgentMetrics::default(),
                        error: "agent".to_string(),
                    },
                    _ => AttemptOutcome::Attempted {
                        patch,
                        metrics: AgentMetrics::default(),
                        reason: TerminalReason::AgentFinished,
                    },
                };
                agent_runs += u32::from(kind != 0);
                let budget = AttemptBudget {
                    used: prior.as_ref().map_or(0, |s| s.agent_attempts),
                    max,
                    infra: prior.as_ref().map_or(0, |s| s.infra_failures),
                };
                let state =
                    instance_state_from_outcome(dir.path(), "x", outcome, 0, budget).unwrap();
                proptest::prop_assert_eq!(state.agent_attempts, agent_runs);
                prior = Some(state);
            }
            proptest::prop_assert!(agent_runs <= max);
        }
    }

    fn diff_state(dir: &Path, id: &str, patch: &str) -> InstanceState {
        let path = diff_path(dir, id);
        write_atomic(&path, patch.as_bytes()).unwrap();
        InstanceState::completed_diff(id, path.display().to_string(), AgentMetrics::default())
    }

    #[test]
    fn account_for_dataset_covers_every_kind_of_instance() {
        let dir = tempfile::tempdir().unwrap();
        write_state(dir.path(), &diff_state(dir.path(), "done", "diff\n")).unwrap();
        write_state(
            dir.path(),
            &InstanceState::infra_failure("infra", AgentMetrics::default(), "no model"),
        )
        .unwrap();
        let lost = diff_state(dir.path(), "lost", "diff\n");
        write_state(dir.path(), &lost).unwrap();
        std::fs::remove_file(diff_path(dir.path(), "lost")).unwrap();
        std::fs::write(state_path(dir.path(), "bad"), "{").unwrap();
        write_state(dir.path(), &diff_state(dir.path(), "foreign", "diff\n")).unwrap();

        let accounts = account_for_dataset(
            dir.path(),
            ["done", "infra", "lost", "bad", "never"],
            &load_all_states(dir.path()).unwrap(),
        );

        let summary: Vec<_> = accounts
            .iter()
            .map(|a| {
                (
                    a.instance_id.as_str(),
                    a.terminal_reason,
                    a.state.is_some(),
                    a.model_patch.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("done", TerminalReason::AgentFinished, true, "diff\n"),
                ("infra", TerminalReason::InfraFailure, true, ""),
                ("lost", TerminalReason::UnreadableState, false, ""),
                ("bad", TerminalReason::UnreadableState, false, ""),
                ("never", TerminalReason::NotAttempted, false, ""),
            ]
        );
    }

    proptest::proptest! {
        #[test]
        fn every_instance_is_accounted_for_and_only_submissions_are_predicted(
            instances in proptest::collection::btree_map("[a-z]{1,8}", 0u8..3, 0..20),
        ) {
            let dir = tempfile::tempdir().unwrap();
            let mut loaded = LoadedStates::default();
            for (id, kind) in &instances {
                match kind {
                    1 => loaded.states.push(diff_state(dir.path(), id, "diff\n")),
                    2 => loaded.states.push(InstanceState::infra_failure(
                        id,
                        AgentMetrics::default(),
                        "x",
                    )),
                    _ => {}
                }
            }
            let accounts = account_for_dataset(
                dir.path(),
                instances.keys().map(String::as_str),
                &loaded,
            );
            write_dataset_report(dir.path(), "m", &accounts).unwrap();
            let ids = |file: &str| -> Vec<String> {
                std::fs::read_to_string(dir.path().join(file))
                    .unwrap()
                    .lines()
                    .map(|l| {
                        serde_json::from_str::<serde_json::Value>(l).unwrap()["instance_id"]
                            .as_str()
                            .unwrap()
                            .to_string()
                    })
                    .collect()
            };
            let all: Vec<String> = instances.keys().cloned().collect();
            let predicted: Vec<String> = instances
                .iter()
                .filter(|(_, kind)| **kind == 1)
                .map(|(id, _)| id.clone())
                .collect();
            proptest::prop_assert_eq!(ids("instances.jsonl"), all);
            proptest::prop_assert_eq!(ids("predictions.jsonl"), predicted);
        }
    }

    #[test]
    fn aggregate_counts_missing_infra_failed_and_unverified() {
        let states = vec![
            InstanceState::completed_diff("a", "p", AgentMetrics::default()),
            InstanceState::infra_failure("b", AgentMetrics::default(), "x"),
        ];
        let card = aggregate_scorecard(&states, 5, meta());
        assert_eq!(card.instances_attempted, 1);
        assert_eq!(card.instances_missing, 3);
        assert_eq!(card.instances_infra_failed, 1);
        assert_eq!(card.instances_unverified, 1);
    }

    #[test]
    fn scorecard_rows_without_the_accounting_counts_still_parse() {
        let mut row = serde_json::to_value(aggregate_scorecard(&[], 1, meta())).unwrap();
        let fields = row.as_object_mut().unwrap();
        for key in [
            "instances_missing",
            "instances_infra_failed",
            "instances_unverified",
        ] {
            assert!(fields.remove(key).is_some());
        }
        let parsed: Scorecard = serde_json::from_value(row).unwrap();
        assert_eq!(parsed.instances_missing, 0);
    }

    #[test]
    fn only_empty_patches_get_a_verdict_without_the_evaluator() {
        assert!(!verdict_without_evaluator("").unwrap().resolved);
        assert!(verdict_without_evaluator("diff\n").is_none());
    }

    // ---------------- ScorecardCategory + v2 schema ----------------

    #[test]
    fn category_serialises_to_snake_case() {
        for cat in ScorecardCategory::ALL {
            let json = serde_json::to_string(&cat).unwrap();
            // Round-trip via serde to confirm the `rename_all = "snake_case"`
            // shape matches `as_str()`.
            assert_eq!(json, format!("\"{}\"", cat.as_str()));
            let parsed: ScorecardCategory = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, cat);
        }
    }

    #[test]
    fn category_from_str_matches_serialised_form() {
        for cat in ScorecardCategory::ALL {
            assert_eq!(ScorecardCategory::from_str(cat.as_str()).unwrap(), cat);
        }
    }

    #[test]
    fn category_from_str_rejects_typos_and_unknown() {
        let err = ScorecardCategory::from_str("nanna-solo").unwrap_err();
        assert!(err.contains("nanna-solo"), "error mentions the bad input");
        assert!(err.contains("nanna_solo"), "error lists valid options");
        assert!(ScorecardCategory::from_str("").is_err());
        assert!(ScorecardCategory::from_str("Nanna_Solo").is_err());
    }

    #[test]
    fn deserialise_rejects_unknown_category_string() {
        let bad = "\"claude_solo_typo\"";
        assert!(serde_json::from_str::<ScorecardCategory>(bad).is_err());
    }

    #[test]
    fn scorecard_v2_round_trips_with_category_and_models() {
        let states =
            vec![
                InstanceState::completed_diff("a", "predictions/a.diff", AgentMetrics::default())
                    .with_verdict(verdict(true)),
            ];
        let m = ScorecardMetadata {
            category: ScorecardCategory::ClaudeMcpClaude,
            orchestrator_model: "claude-opus-4-7",
            worker_model: Some("claude-opus-4-7"),
            ..meta()
        };
        let card = aggregate_scorecard(&states, 1, m);
        assert_eq!(card.schema_version, SCORECARD_SCHEMA_VERSION);
        assert_eq!(card.category, ScorecardCategory::ClaudeMcpClaude);
        assert_eq!(card.orchestrator_model, "claude-opus-4-7");
        assert_eq!(card.worker_model.as_deref(), Some("claude-opus-4-7"));
        // `model` is the v1-compat duplicate of orchestrator_model.
        assert_eq!(card.model, card.orchestrator_model);

        let json = serde_json::to_string(&card).unwrap();
        let parsed: Scorecard = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, card);
    }

    #[test]
    fn scorecard_solo_track_has_no_worker_model() {
        let states =
            vec![
                InstanceState::completed_diff("a", "predictions/a.diff", AgentMetrics::default())
                    .with_verdict(verdict(true)),
            ];
        let m = ScorecardMetadata {
            category: ScorecardCategory::ClaudeSolo,
            orchestrator_model: "claude-opus-4-7",
            worker_model: None,
            ..meta()
        };
        let card = aggregate_scorecard(&states, 1, m);
        assert_eq!(card.category, ScorecardCategory::ClaudeSolo);
        assert!(card.worker_model.is_none());

        // JSON should serialise `worker_model` as null (or omit if None
        // — serde_json default emits `"worker_model":null`); a v2 reader
        // must accept both shapes.
        let json = serde_json::to_string(&card).unwrap();
        assert!(
            json.contains("\"worker_model\":null"),
            "expected explicit null in JSON: {json}"
        );
    }

    #[test]
    fn scorecard_v1_payload_is_rejected_under_v2_struct() {
        // A v1-shaped JSON line lacks `category` / `orchestrator_model`
        // and must therefore fail to parse as a [`Scorecard`]. This is
        // the *intended* breakage: pause-the-loop coordination notes in
        // the dev plan exist precisely so no v1 row ever gets written.
        let v1 = serde_json::json!({
            "schema_version": 1,
            "date": "2026-05-08T08:30:00Z",
            "commit": "abc1234",
            "branch": "feat/score",
            "pr": null,
            "model": "gemma4:e4b",
            "dataset": "princeton-nlp/SWE-bench_Lite",
            "instances_total": 1,
            "instances_attempted": 1,
            "instances_resolved": 1,
            "score_pct": 100.0,
            "is_complete": true,
            "state_dir": "evals/scorecards/state/local-1"
        });
        let r: Result<Scorecard, _> = serde_json::from_value(v1);
        assert!(r.is_err(), "v1 row must not deserialise as v2 Scorecard");
    }
}
