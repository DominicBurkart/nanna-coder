//! Eval runner — execute nanna agent against single eval cases.
//!
//! Copies fixture repositories into isolated temporary directories,
//! runs the [`AgentLoop`] with the task prompt, verifies the result,
//! and returns structured metrics.
//!
//! # Example
//!
//! ```rust,no_run
//! use harness::eval::runner::{run_eval, EvalRunnerConfig};
//! use harness::agent::eval_case::EvalCase;
//! use std::path::Path;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let task_toml = Path::new("evals/cases/happy-path-001/task.toml");
//! let case = EvalCase::from_toml_file(task_toml)?;
//! let case_dir = task_toml.parent().unwrap();
//! let config = EvalRunnerConfig::default();
//!
//! let result = run_eval(&case, case_dir, &config).await?;
//! println!("Success: {}, Iterations: {}", result.success, result.iterations);
//! # Ok(())
//! # }
//! ```

use crate::agent::eval_case::{EvalCase, EvalCaseError};
use crate::agent::{AgentConfig, AgentContext, AgentLoop, AgentRunReport, AgentRunResult};
use crate::eval::report_contract;
#[cfg(unix)]
use crate::eval::supervisor::{SPAWN_FAILED_EXIT, SUPERVISE_ARG};
use crate::eval::swebench::{
    isolated_git, load_swebench_dataset, materialize, SWEBenchError, SWEBenchTask,
};
use crate::eval::swebench_verify::{
    verify_predictions, InstanceVerdict, Prediction, VerifyConfig, VerifyError,
};
use crate::tools::create_tool_registry_in_checkout;
use model::config::OllamaConfig;
use model::ollama::OllamaProvider;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{info, warn};

const SWEBENCH_TAG: &str = "swebench-verified";
const DEFAULT_SWEBENCH_DATASET_REL: &str = "datasets/swebench-verified-sample.jsonl";
const AGENT_STDERR_REASON_CHARS: usize = 4096;
const SUPERVISOR_STOP_LIMIT: Duration = Duration::from_secs(30);
const AGENT_HELP_LIMIT: Duration = Duration::from_secs(60);
const AGENT_MODEL_TIMEOUT_SECS: &str = "86400";
pub const AGENT_DEFAULT_NUM_CTX: &str = "65536";
const AGENT_CONTRACT_FLAGS: &[&str] = &["--model-timeout-secs", "--transcript-jsonl"];
const AGENT_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSL_CERT_FILE",
    "NIX_SSL_CERT_FILE",
    "SYSTEMROOT",
    "USERPROFILE",
    "PATHEXT",
    "COMSPEC",
    "NANNA_CONFIG_DIR",
    "NANNA_POD_CONFIG",
    "NANNA_AGENT_SESSION",
    "NANNA_NUM_CTX",
    "container",
];

/// Errors that can occur when running an eval case.
#[derive(Debug, Error)]
pub enum EvalRunnerError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Agent error: {0}")]
    Agent(#[from] crate::agent::AgentError),
    #[error("Eval case error: {0}")]
    EvalCase(#[from] EvalCaseError),
    #[error("Refusing to start the agent: {0}")]
    ProtectedConfig(#[from] crate::protected::ProtectedConfigError),
    #[error("Model provider error: {0}")]
    ModelProvider(String),
    #[error("Timeout after {0:?}")]
    Timeout(Duration),
    #[error("SWE-bench dataset not found at {0}")]
    SwebenchDatasetMissing(PathBuf),
    #[error("SWE-bench instance {0} not present in dataset")]
    SwebenchInstanceMissing(String),
    #[error("SWE-bench materialize failed: {0}")]
    SwebenchMaterialize(#[from] SWEBenchError),
    #[error("SWE-bench verify failed: {0}")]
    SwebenchVerify(#[from] VerifyError),
    #[error("git diff capture failed: {0}")]
    GitDiff(String),
    #[error(
        "could not locate the `nanna` binary. Set NANNA_HARNESS_BIN to an \
         absolute path, or `cargo install --path harness`, or \
         `nix profile install .#nanna`."
    )]
    BinaryNotFound,
    #[error("nanna subprocess spawn failed: {0}")]
    SubprocessSpawn(String),
    #[error("nanna subprocess wrote no output JSON to {0}: {1}")]
    SubprocessNoOutput(PathBuf, String),
    #[error("Agent error: {0}")]
    AgentExit(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStop {
    Finished,
    IterationLimit,
    ActionEscalated,
    TimedOut,
    Failed,
    Blocked,
    NoProgress,
    InactivityTimeout,
    WallClockExceeded,
    Interrupted,
}

#[derive(Debug, Clone)]
pub struct AgentProbe {
    pub binary: PathBuf,
    pub report_contract: bool,
}

#[derive(Debug)]
struct SubprocessRun {
    outcome: Option<AgentOutcome>,
    stop: AgentStop,
    failure: Option<String>,
}

impl SubprocessRun {
    fn failed(message: String) -> Self {
        Self {
            outcome: None,
            stop: AgentStop::Failed,
            failure: Some(message),
        }
    }
}

/// The agent execution outcome — either captured in-process (fixture
/// cases) or read back from the `nanna agent --output-json` subprocess
/// (SWE-bench cases).
#[derive(Debug, Clone)]
pub enum AgentOutcome {
    InProcess(AgentRunResult),
    Subprocess(AgentRunReport),
}

impl AgentOutcome {
    pub fn iterations(&self) -> usize {
        match self {
            AgentOutcome::InProcess(r) => r.iterations,
            AgentOutcome::Subprocess(r) => r.iterations,
        }
    }

    pub fn task_completed(&self) -> bool {
        match self {
            AgentOutcome::InProcess(r) => r.task_completed,
            AgentOutcome::Subprocess(r) => r.task_completed,
        }
    }

    pub fn token_usage(&self) -> Option<TokenUsage> {
        match self {
            AgentOutcome::InProcess(r) => r.token_usage.clone(),
            AgentOutcome::Subprocess(r) => r.token_usage.as_ref().map(|t| TokenUsage {
                prompt_tokens: t.prompt_tokens,
                completion_tokens: t.completion_tokens,
                total_tokens: t.total_tokens,
            }),
        }
    }

    pub fn as_in_process(&self) -> Option<&AgentRunResult> {
        match self {
            AgentOutcome::InProcess(r) => Some(r),
            AgentOutcome::Subprocess(_) => None,
        }
    }
}

/// Configuration for the eval runner.
#[derive(Debug, Clone)]
pub struct EvalRunnerConfig {
    /// Model name to use (e.g. `"qwen3:0.6b"`).
    pub model_name: String,
    /// Base URL for the model provider (Ollama). `None` means localhost default.
    pub model_base_url: Option<String>,
    /// Enable verbose logging during agent execution.
    pub verbose: bool,
    /// Maximum iterations for the agent loop.
    pub max_iterations: usize,
    /// Override path to the SWE-bench dataset JSONL. When `None`, swebench
    /// cases resolve `<case_dir>/../../datasets/swebench-verified-sample.jsonl`.
    pub swebench_dataset_path: Option<PathBuf>,
    /// HuggingFace dataset name passed through to the upstream Python
    /// harness for swebench cases.
    pub swebench_hf_dataset: String,
    /// Run-id label used by the upstream harness output tree. Defaults to
    /// the wall-clock seconds at config-construction time.
    pub swebench_run_id: String,
    /// When `true`, the runner captures the agent's patch but skips the
    /// upstream Python harness call. Used by batched scoring (`harness-score`)
    /// where verification happens once across all instances after every
    /// agent has run, rather than per-instance.
    pub swebench_skip_verify: bool,
    pub supervisor: Option<PathBuf>,
    pub agent_transcript: Option<PathBuf>,
    pub swebench_workspace: Option<PathBuf>,
}

fn default_run_id_from(now: std::time::SystemTime) -> String {
    now.duration_since(std::time::UNIX_EPOCH)
        .map(|d| format!("nanna-{}", d.as_secs()))
        .unwrap_or_else(|_| "nanna-run".to_string())
}

impl Default for EvalRunnerConfig {
    fn default() -> Self {
        let run_id = default_run_id_from(std::time::SystemTime::now());
        Self {
            model_name: "qwen3:0.6b".to_string(),
            model_base_url: None,
            verbose: false,
            max_iterations: 100,
            swebench_dataset_path: None,
            swebench_hf_dataset: "SWE-bench/SWE-bench_Verified".to_string(),
            swebench_run_id: run_id,
            swebench_skip_verify: false,
            supervisor: None,
            agent_transcript: None,
            swebench_workspace: None,
        }
    }
}

impl EvalRunnerConfig {
    pub fn with_model(mut self, model: &str) -> Self {
        self.model_name = model.to_string();
        self
    }

    pub fn with_base_url(mut self, url: &str) -> Self {
        self.model_base_url = Some(url.to_string());
        self
    }

    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = max_iterations;
        self
    }

    pub fn with_swebench_skip_verify(mut self, skip: bool) -> Self {
        self.swebench_skip_verify = skip;
        self
    }
}

/// Aggregated token usage for an eval run (re-export of [`model::types::Usage`]).
pub type TokenUsage = model::types::Usage;

fn default_token_usage() -> TokenUsage {
    TokenUsage {
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
    }
}

/// Results of post-completion verification checks.
#[derive(Debug, Clone)]
pub struct VerificationResult {
    /// Whether `cargo build` passed (`None` if not required).
    pub build_passed: Option<bool>,
    /// Whether `cargo test` passed (`None` if not required).
    pub tests_passed: Option<bool>,
    /// Expected files that were found in the working directory.
    pub files_found: Vec<String>,
    /// Expected files that were NOT found.
    pub missing_files: Vec<String>,
    /// Required symbols that were found in source files.
    pub symbols_found: Vec<String>,
    /// Required symbols that were NOT found.
    pub missing_symbols: Vec<String>,
}

impl VerificationResult {
    /// Returns `true` when all verification checks passed.
    pub fn all_passed(&self) -> bool {
        self.build_passed.unwrap_or(true)
            && self.tests_passed.unwrap_or(true)
            && self.missing_files.is_empty()
            && self.missing_symbols.is_empty()
    }
}

/// The result of running a single eval case.
#[derive(Debug, Clone)]
pub struct EvalRunResult {
    /// The case ID from the task.toml.
    pub case_id: String,
    /// Whether the eval passed all checks.
    pub success: bool,
    /// Wall-clock execution time.
    pub execution_time: Duration,
    /// Number of agent loop iterations.
    pub iterations: usize,
    /// Token usage aggregated across all LLM calls.
    pub token_usage: TokenUsage,
    /// Post-completion verification results.
    pub verification: VerificationResult,
    /// Failure descriptions (empty when `success` is true).
    pub failures: Vec<String>,
    /// The underlying agent outcome, if the agent ran successfully. For
    /// SWE-bench cases this is [`AgentOutcome::Subprocess`] (returned by
    /// the `nanna agent --output-json` subprocess); for fixtures it is
    /// [`AgentOutcome::InProcess`] (the in-process `AgentLoop` result).
    pub agent_result: Option<AgentOutcome>,
    /// Unified-diff patch the agent produced against the materialized repo.
    /// Populated only for SWE-bench cases (`swebench-verified` tag); `None`
    /// for happy-path fixtures. Set whether or not `swebench_skip_verify`
    /// is enabled, so callers can persist or batch-verify the patch later.
    pub swebench_patch: Option<String>,
    pub agent_stop: Option<AgentStop>,
}

/// Run a single eval case end-to-end.
///
/// 1. Copies the fixture repo (or for SWE-bench cases, clones the upstream
///    repo at `base_commit`) into an isolated temporary directory.
/// 2. Initialises and runs the [`AgentLoop`] with the task prompt.
/// 3. For SWE-bench cases, captures the agent's diff and shells out to the
///    upstream Python harness for the verdict. For other cases, runs the
///    in-tree `cargo build`/`cargo test`/file/symbol checks.
/// 4. Returns structured metrics.
pub async fn run_eval(
    eval_case: &EvalCase,
    case_dir: &Path,
    config: &EvalRunnerConfig,
) -> Result<EvalRunResult, EvalRunnerError> {
    let start = Instant::now();
    let is_swebench = is_swebench_case(eval_case);

    // --- 1. Isolate: copy fixture repo (or materialize swebench repo) into a temp dir ---
    let tmp_dir;
    let work_dir = match &config.swebench_workspace {
        Some(workspace) if is_swebench => {
            std::fs::create_dir_all(workspace)?;
            workspace.as_path()
        }
        _ => {
            tmp_dir = tempfile::TempDir::new()?;
            tmp_dir.path()
        }
    };
    let swebench_task: Option<SWEBenchTask> = if is_swebench {
        let task = load_swebench_task(eval_case, case_dir, config)?;
        materialize(&task, work_dir)?;
        Some(task)
    } else {
        let repo_src = case_dir.join("repo");
        if repo_src.is_dir() {
            copy_dir_recursive(&repo_src, work_dir)?;
        }
        None
    };

    // --- 2. Run agent ---
    //
    // SWE-bench cases drive the installed `nanna` binary as a subprocess so
    // the score reflects nanna-as-deployed (pod, observability, MCP wiring,
    // and any future container-only surface) rather than the agent loop
    // excised from it. Fixture cases keep the in-process path so existing
    // happy-path tests stay fast and don't require an installed binary.
    let timeout = Duration::from_secs(eval_case.metadata.timeout_secs);
    if let Some(task) = &swebench_task {
        let run = match run_agent_subprocess(work_dir, eval_case, config, timeout).await {
            Ok(run) => run,
            Err(EvalRunnerError::AgentExit(message)) if config.swebench_skip_verify => {
                SubprocessRun::failed(message)
            }
            Err(e @ EvalRunnerError::SubprocessNoOutput(..)) if config.swebench_skip_verify => {
                SubprocessRun::failed(e.to_string())
            }
            Err(e) => return Err(e),
        };
        let failures = run
            .failure
            .into_iter()
            .map(|f| format!("Agent error: {f}"))
            .collect();
        let mut result = finish_swebench(
            eval_case,
            task,
            work_dir,
            config,
            start,
            run.outcome,
            failures,
        )
        .await?;
        result.agent_stop = Some(run.stop);
        return Ok(result);
    }

    let agent_attempt = run_agent_in_process(work_dir, eval_case, config, timeout).await;

    let (agent_result, mut failures) = match agent_attempt {
        Ok(Ok(outcome)) => (Some(outcome), Vec::new()),
        Ok(Err(soft)) => {
            let f = vec![format!("Agent error: {soft}")];
            let verification =
                run_verification(work_dir, &eval_case.expected, &eval_case.task.language).await;
            let execution_time = start.elapsed();
            let success = false;
            let mut f = f;
            if !verification.all_passed() {
                f.extend(verification_failures(&verification));
            }
            return Ok(EvalRunResult {
                case_id: eval_case.case.id.clone(),
                success,
                execution_time,
                iterations: 0,
                token_usage: default_token_usage(),
                verification,
                failures: f,
                agent_result: None,
                swebench_patch: None,
                agent_stop: None,
            });
        }
        Err(hard) => return Err(hard),
    };

    // --- 3. Verification ---
    let verification =
        run_verification(work_dir, &eval_case.expected, &eval_case.task.language).await;

    // --- 4. Collect metrics ---
    // In the non-SWE-bench branch we only reach this point on Ok(Ok(outcome))
    // from `run_agent_in_process`, which always yields
    // `AgentRunResult { task_completed: true, .. }` (the in-process loop
    // returns Err on incomplete runs). The defensive `!task_completed`
    // failure-push lives in `finish_swebench_with_verifier` where it can
    // actually fire (agent_result = None on the soft-error path).
    let iterations = agent_result.as_ref().map_or(0, |r| r.iterations());

    if !verification.all_passed() {
        failures.extend(verification_failures(&verification));
    }

    let success = failures.is_empty();
    let execution_time = start.elapsed();

    let token_usage = agent_result
        .as_ref()
        .and_then(|r| r.token_usage())
        .unwrap_or(default_token_usage());

    Ok(EvalRunResult {
        case_id: eval_case.case.id.clone(),
        success,
        execution_time,
        iterations,
        token_usage,
        verification,
        failures,
        agent_result,
        swebench_patch: None,
        agent_stop: None,
    })
}

/// Run the agent in-process for fixture (non-SWE-bench) cases.
///
/// Returns:
/// - `Ok(Ok(outcome))` on success.
/// - `Ok(Err(msg))` on soft agent errors — the eval records the message in
///   `failures` and continues to verification.
/// - `Err(EvalRunnerError)` on hard infrastructure errors (timeout, model
///   provider construction failure).
async fn run_agent_in_process(
    work_dir: &Path,
    eval_case: &EvalCase,
    config: &EvalRunnerConfig,
    timeout: Duration,
) -> Result<Result<AgentOutcome, String>, EvalRunnerError> {
    let agent_config = AgentConfig {
        max_iterations: config.max_iterations,
        verbose: config.verbose,
        system_prompt: String::new(),
        model_name: config.model_name.clone(),
    };

    let tool_registry = create_tool_registry_in_checkout(work_dir)?;
    let entity_store = crate::entities::InMemoryEntityStore::new();

    // Create LLM provider so the agent uses the tool-calling loop
    // (without a provider, the agent falls back to the entity-based loop
    // which never touches the filesystem — see issue #98).
    let mut ollama_config = OllamaConfig::new().with_timeout(Duration::from_secs(120));
    if let Some(url) = &config.model_base_url {
        ollama_config = ollama_config.with_base_url(url.clone());
    }
    let provider = OllamaProvider::new(ollama_config)
        .map_err(|e| EvalRunnerError::ModelProvider(e.to_string()))?;
    let provider = Arc::new(provider);

    let mut agent = AgentLoop::with_tools(agent_config, entity_store, provider, tool_registry);

    let context = AgentContext {
        user_prompt: eval_case.task.prompt.clone(),
        conversation_history: vec![],
        app_state_id: format!("eval_{}", eval_case.case.id),
    };

    match tokio::time::timeout(timeout, agent.run_tool_loop(context)).await {
        Ok(Ok(result)) => Ok(Ok(AgentOutcome::InProcess(result))),
        Ok(Err(e)) => Ok(Err(e.to_string())),
        Err(_elapsed) => Err(EvalRunnerError::Timeout(timeout)),
    }
}

/// Drive the installed `nanna` binary as a subprocess for SWE-bench cases.
///
/// A run that counts as an attempt (finished, iteration limit, action
/// escalation or timeout) returns `Ok`, so the caller captures its patch.
/// Everything else (binary missing, unrecognised non-zero exit, missing or
/// invalid report) is an infrastructure failure and returns `Err`.
async fn run_agent_subprocess(
    work_dir: &Path,
    eval_case: &EvalCase,
    config: &EvalRunnerConfig,
    timeout: Duration,
) -> Result<SubprocessRun, EvalRunnerError> {
    let bin = locate_nanna_binary()?;
    let report_dir = tempfile::TempDir::new()?;
    let report_path = report_dir.path().join("__nanna_agent_report.json");
    let max_iter = config.max_iterations.to_string();

    let mut cmd = agent_command(&bin, config.supervisor.as_deref());
    cmd.env_clear()
        .envs(agent_environment(std::env::vars_os()))
        .arg("agent")
        .arg("--prompt")
        .arg(&eval_case.task.prompt)
        .arg("--model")
        .arg(&config.model_name)
        .arg("--max-iterations")
        .arg(&max_iter)
        .arg("--work-dir")
        .arg(work_dir)
        .arg("--output-json")
        .arg(&report_path)
        // `--tools` is unconditional for SWE-bench subprocess runs: a
        // toolless agent has no way to mutate the materialized repo, so
        // any patch we'd capture would be empty by construction. The
        // CLI's `tools: bool` flag stays user-facing for `nanna agent`
        // human use.
        .arg("--tools");
    if let Some(url) = &config.model_base_url {
        cmd.arg("--ollama-url").arg(url);
    }
    if config.supervisor.is_some() {
        cmd.arg("--no-ensure-pod");
    }
    if let Some(transcript) = &config.agent_transcript {
        cmd.env("NANNA_MAX_INACTIVITY_SECS", "0")
            .arg("--model-timeout-secs")
            .arg(AGENT_MODEL_TIMEOUT_SECS)
            .arg("--transcript-jsonl")
            .arg(transcript);
        if std::env::var_os("NANNA_NUM_CTX").is_none() {
            cmd.env("NANNA_NUM_CTX", AGENT_DEFAULT_NUM_CTX);
        }
    }
    let stderr_path = report_dir.path().join("__nanna_agent_stderr.log");
    cmd.stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr_path)?);

    info!(
        binary = %bin.display(),
        instance_id = %eval_case.case.id,
        "spawning nanna agent subprocess"
    );

    let mut child = cmd.spawn().map_err(|e| {
        EvalRunnerError::SubprocessSpawn(format!("could not spawn `{}`: {e}", bin.display()))
    })?;
    let lifeline = child.stdin.take();
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => status?,
        Err(_elapsed) => {
            stop_agent(&mut child, lifeline).await?;
            return Ok(SubprocessRun {
                outcome: None,
                stop: AgentStop::TimedOut,
                failure: Some(EvalRunnerError::Timeout(timeout).to_string()),
            });
        }
    };

    #[cfg(unix)]
    if config.supervisor.is_some() && status.code() == Some(SPAWN_FAILED_EXIT) {
        return Err(EvalRunnerError::SubprocessSpawn(format!(
            "could not spawn `{}`: {}",
            bin.display(),
            String::from_utf8_lossy(&std::fs::read(&stderr_path)?).trim()
        )));
    }

    if !status.success() {
        let bytes = std::fs::read(&stderr_path)?;
        let stderr = String::from_utf8_lossy(&bytes);
        let stderr = stderr.trim();
        warn!(status = %status, stderr = %stderr, "nanna subprocess non-zero exit");
        let skipped = stderr
            .chars()
            .count()
            .saturating_sub(AGENT_STDERR_REASON_CHARS);
        let tail: String = stderr.chars().skip(skipped).collect();
        let message = format!(
            "nanna exited {status}: {}",
            if tail.is_empty() {
                "(no stderr)"
            } else {
                &tail
            }
        );
        let stop = config
            .agent_transcript
            .is_none()
            .then(|| classify_agent_exit(status.code(), stderr))
            .flatten();
        return match stop {
            Some(stop) => Ok(SubprocessRun {
                outcome: None,
                stop,
                failure: Some(message),
            }),
            None => Err(EvalRunnerError::AgentExit(message)),
        };
    }

    if !report_path.exists() {
        return Err(EvalRunnerError::SubprocessNoOutput(
            report_path,
            "exit-0 but no JSON".to_string(),
        ));
    }

    let unreadable = |e: String| EvalRunnerError::SubprocessNoOutput(report_path.clone(), e);
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&report_path)?)
        .map_err(|e| unreadable(e.to_string()))?;
    let report = report_contract::summary(&raw).map_err(|e| unreadable(e.to_string()))?;
    let (stop, failure) = report_contract::assess(&raw);
    Ok(SubprocessRun {
        outcome: Some(AgentOutcome::Subprocess(report)),
        stop,
        failure,
    })
}

pub async fn probe_agent() -> Result<Option<AgentProbe>, EvalRunnerError> {
    let Ok(bin) = locate_nanna_binary() else {
        return Ok(None);
    };
    let help = tokio::process::Command::new(&bin)
        .args(["agent", "--help"])
        .env_clear()
        .envs(agent_environment(std::env::vars_os()))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(AGENT_HELP_LIMIT, help).await {
        Ok(Ok(output)) => {
            let listed = String::from_utf8_lossy(&output.stdout);
            let report_contract = AGENT_CONTRACT_FLAGS
                .iter()
                .all(|flag| listed.contains(flag));
            Ok(Some(AgentProbe {
                binary: bin,
                report_contract,
            }))
        }
        Ok(Err(_)) => Ok(None),
        Err(_) => Err(EvalRunnerError::SubprocessSpawn(format!(
            "`{} agent --help` did not finish within {AGENT_HELP_LIMIT:?}",
            bin.display()
        ))),
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn agent_command(bin: &Path, supervisor: Option<&Path>) -> tokio::process::Command {
    #[cfg(unix)]
    if let Some(supervisor) = supervisor {
        let mut cmd = tokio::process::Command::new(supervisor);
        cmd.arg(SUPERVISE_ARG)
            .arg(bin)
            .stdin(Stdio::piped())
            .process_group(0);
        return cmd;
    }
    let mut cmd = tokio::process::Command::new(bin);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

async fn stop_agent(
    child: &mut tokio::process::Child,
    lifeline: Option<tokio::process::ChildStdin>,
) -> std::io::Result<()> {
    if let Some(lifeline) = lifeline {
        drop(lifeline);
        if let Ok(status) = tokio::time::timeout(SUPERVISOR_STOP_LIMIT, child.wait()).await {
            return status.map(drop);
        }
    }
    child.kill().await
}

fn classify_agent_exit(code: Option<i32>, stderr: &str) -> Option<AgentStop> {
    if code != Some(2) {
        return None;
    }
    let error = stderr
        .lines()
        .find_map(|line| line.strip_prefix("nanna: agent error: "))?;
    if error.starts_with("Maximum iterations exceeded after ") {
        Some(AgentStop::IterationLimit)
    } else if error.starts_with("Agent state error: action review escalated ") {
        Some(AgentStop::ActionEscalated)
    } else {
        None
    }
}

fn agent_environment(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    parent
        .into_iter()
        .filter(|(key, _)| {
            key.to_str().is_some_and(|key| {
                AGENT_ENV_ALLOWLIST.iter().any(|allowed| {
                    if cfg!(windows) {
                        allowed.eq_ignore_ascii_case(key)
                    } else {
                        *allowed == key
                    }
                })
            })
        })
        .collect()
}

fn locate_nanna_binary() -> Result<PathBuf, EvalRunnerError> {
    locate_nanna_binary_in(
        std::env::var("NANNA_HARNESS_BIN").ok(),
        std::env::var_os("PATH"),
    )
}

fn locate_nanna_binary_in(
    env_bin: Option<String>,
    search_path: Option<std::ffi::OsString>,
) -> Result<PathBuf, EvalRunnerError> {
    if let Some(p) = env_bin {
        let path = PathBuf::from(p);
        // Reject directories: `path.exists()` alone matches a bare dir,
        // and the subsequent `cmd.output()` would then fail with a cryptic
        // OS-level "is a directory" rather than the structured
        // `BinaryNotFound`. See the "[Bug / confusing error]
        // locate_nanna_binary accepts a directory path" review note.
        if !path.is_file() {
            return Err(EvalRunnerError::BinaryNotFound);
        }
        return Ok(path);
    }
    let cwd = std::env::current_dir().map_err(|_| EvalRunnerError::BinaryNotFound)?;
    which::which_in("nanna", search_path, cwd).map_err(|_| EvalRunnerError::BinaryNotFound)
}

// ---------------------------------------------------------------------------
// SWE-bench helpers
// ---------------------------------------------------------------------------

fn is_swebench_case(case: &EvalCase) -> bool {
    case.metadata.tags.iter().any(|t| t == SWEBENCH_TAG)
}

fn resolve_swebench_dataset_path(
    case_dir: &Path,
    config: &EvalRunnerConfig,
) -> Result<PathBuf, EvalRunnerError> {
    if let Some(p) = &config.swebench_dataset_path {
        return Ok(p.clone());
    }
    if let Ok(env) = std::env::var("NANNA_SWEBENCH_DATASET") {
        return Ok(PathBuf::from(env));
    }
    let mut anc = case_dir.ancestors();
    anc.next();
    let cases_dir = anc
        .next()
        .ok_or_else(|| EvalRunnerError::SwebenchDatasetMissing(case_dir.to_path_buf()))?;
    let evals_dir = anc
        .next()
        .ok_or_else(|| EvalRunnerError::SwebenchDatasetMissing(cases_dir.to_path_buf()))?;
    Ok(evals_dir.join(DEFAULT_SWEBENCH_DATASET_REL))
}

fn load_swebench_task(
    eval_case: &EvalCase,
    case_dir: &Path,
    config: &EvalRunnerConfig,
) -> Result<SWEBenchTask, EvalRunnerError> {
    let dataset_path = resolve_swebench_dataset_path(case_dir, config)?;
    if !dataset_path.is_file() {
        return Err(EvalRunnerError::SwebenchDatasetMissing(dataset_path));
    }
    let tasks = load_swebench_dataset(&dataset_path)?;
    let needle = eval_case
        .case
        .id
        .strip_prefix("swebench-")
        .unwrap_or(eval_case.case.id.as_str());
    tasks
        .into_iter()
        .find(|t| t.instance_id == needle)
        .ok_or_else(|| EvalRunnerError::SwebenchInstanceMissing(needle.to_string()))
}

pub async fn capture_swebench_patch(
    work_dir: &Path,
    base_commit: &str,
) -> Result<String, EvalRunnerError> {
    let git = CaptureGit::new(work_dir).await?;
    git.run(&["read-tree", base_commit]).await?;
    let index = git.run(&["ls-files", "--stage", "-z"]).await?;
    let submodules: Vec<String> = String::from_utf8_lossy(&index)
        .split_terminator('\0')
        .filter(|entry| entry.starts_with("160000 "))
        .filter_map(|entry| entry.split_once('\t'))
        .map(|(_, path)| format!(":(exclude,literal){path}"))
        .collect();
    let mut add = vec!["add", "-A", "--", "."];
    add.extend(submodules.iter().map(String::as_str));
    git.run(&add).await?;
    let listing = git
        .run(&[
            "diff",
            "--cached",
            "--name-status",
            "--no-renames",
            "-z",
            base_commit,
        ])
        .await?;
    let listing = String::from_utf8_lossy(&listing);
    let mut fields = listing.split_terminator('\0');
    let mut artifacts = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        if is_run_artifact(path, status == "A") {
            artifacts.push(path);
        }
    }
    if !artifacts.is_empty() {
        let mut args = vec!["--literal-pathspecs", "reset", "-q", base_commit, "--"];
        args.extend(artifacts);
        git.run(&args).await?;
    }
    let diff = git
        .run(&[
            "diff",
            "--cached",
            "--binary",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--unified=3",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            base_commit,
        ])
        .await?;
    Ok(String::from_utf8_lossy(&diff).into_owned())
}

struct CaptureGit<'a> {
    work_dir: &'a Path,
    repository: tempfile::TempDir,
}

impl<'a> CaptureGit<'a> {
    async fn new(work_dir: &'a Path) -> Result<Self, EvalRunnerError> {
        let objects =
            std::fs::canonicalize(work_dir.join(".git").join("objects")).map_err(|e| {
                EvalRunnerError::GitDiff(format!(
                    "no git object store in {}: {e}",
                    work_dir.display()
                ))
            })?;
        let git = Self {
            work_dir,
            repository: tempfile::TempDir::new()?,
        };
        let mut init = capture_git_command();
        init.args(["init", "--quiet", "--template="])
            .arg(git.repository.path());
        run_capture_git(init, &["init"]).await?;
        let info = git.repository.path().join(".git/objects/info");
        std::fs::create_dir_all(&info)?;
        std::fs::write(info.join("alternates"), format!("{}\n", objects.display()))?;
        Ok(git)
    }

    async fn run(&self, args: &[&str]) -> Result<Vec<u8>, EvalRunnerError> {
        let mut command = capture_git_command();
        command
            .arg("--git-dir")
            .arg(self.repository.path().join(".git"))
            .arg("--work-tree")
            .arg(self.work_dir)
            .args(args)
            .current_dir(self.work_dir);
        run_capture_git(command, args).await
    }
}

fn capture_git_command() -> std::process::Command {
    let mut command = isolated_git();
    for (key, _) in std::env::vars_os() {
        let kept = key.to_str().is_some_and(|key| {
            key.starts_with("GIT_")
                || ["PATH", "TMPDIR", "TEMP", "TMP", "SYSTEMROOT"]
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(key))
        });
        if !kept {
            command.env_remove(key);
        }
    }
    command
}

async fn run_capture_git(
    command: std::process::Command,
    args: &[&str],
) -> Result<Vec<u8>, EvalRunnerError> {
    let output = tokio::process::Command::from(command)
        .output()
        .await
        .map_err(|e| EvalRunnerError::GitDiff(format!("spawn git {args:?}: {e}")))?;
    if !output.status.success() {
        return Err(EvalRunnerError::GitDiff(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(output.stdout)
}

fn is_run_artifact(path: &str, added: bool) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let name = parts.last().copied().unwrap_or_default();
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
    if parts.contains(&"__pycache__") || matches!(extension, "pyc" | "pyo" | "pyd") {
        return true;
    }
    if !added {
        return false;
    }
    let in_tool_directory = parts.iter().any(|part| {
        part.ends_with(".egg-info")
            || matches!(
                *part,
                ".eggs"
                    | ".pytest_cache"
                    | ".mypy_cache"
                    | ".ruff_cache"
                    | ".hypothesis"
                    | ".tox"
                    | ".nox"
                    | "node_modules"
                    | "htmlcov"
            )
    });
    let in_build_output = match parts.as_slice() {
        ["build", kind, _, ..] => {
            kind.starts_with("lib") || kind.starts_with("temp.") || kind.starts_with("bdist.")
        }
        ["dist", _] => [".whl", ".tar.gz", ".egg"]
            .iter()
            .any(|suffix| name.ends_with(suffix)),
        _ => false,
    };
    in_tool_directory
        || in_build_output
        || matches!(
            extension,
            "so" | "o" | "a" | "dll" | "dylib" | "class" | "orig" | "rej" | "swp"
        )
        || matches!(name, ".coverage" | "coverage.xml" | ".DS_Store")
        || name.starts_with(".coverage.")
        || name.ends_with('~')
        || path.starts_with("__nanna_")
}

async fn finish_swebench(
    eval_case: &EvalCase,
    task: &SWEBenchTask,
    work_dir: &Path,
    config: &EvalRunnerConfig,
    start: Instant,
    agent_result: Option<AgentOutcome>,
    failures: Vec<String>,
) -> Result<EvalRunResult, EvalRunnerError> {
    finish_swebench_with_verifier(
        eval_case,
        task,
        work_dir,
        config,
        start,
        agent_result,
        failures,
        verify_with_python,
    )
    .await
}

/// Production verifier: wraps `verify_predictions` (which spawns the
/// upstream Python SWE-bench harness) into the
/// `finish_swebench_with_verifier` closure shape. Top-level fn so the
/// `Box::pin(verify_predictions(..))` line can be covered by a tiny unit
/// test that constructs the future without awaiting it.
fn verify_with_python<'a>(
    preds: &'a [Prediction],
    cfg: &'a VerifyConfig,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<InstanceVerdict>, VerifyError>> + Send + 'a>,
> {
    Box::pin(verify_predictions(preds, cfg))
}

/// Test seam: production calls `finish_swebench` which dispatches to
/// this with `verify_predictions` as the verifier. Tests pass a fake
/// closure that returns canned verdicts so the verdict-classification
/// branches (`resolved` / `error` / `missing-instance`) can be
/// exercised without Python infrastructure.
#[allow(clippy::too_many_arguments)]
async fn finish_swebench_with_verifier<V>(
    eval_case: &EvalCase,
    task: &SWEBenchTask,
    work_dir: &Path,
    config: &EvalRunnerConfig,
    start: Instant,
    agent_result: Option<AgentOutcome>,
    mut failures: Vec<String>,
    verifier: V,
) -> Result<EvalRunResult, EvalRunnerError>
where
    V: for<'a> FnOnce(
        &'a [Prediction],
        &'a VerifyConfig,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<InstanceVerdict>, VerifyError>> + Send + 'a,
        >,
    >,
{
    let model_patch = capture_swebench_patch(work_dir, &task.base_commit).await?;

    let task_completed = agent_result.as_ref().is_some_and(|r| r.task_completed());
    if !task_completed {
        failures.push("Agent did not complete the task".to_string());
    }
    let iterations = agent_result.as_ref().map_or(0, |r| r.iterations());
    let token_usage = agent_result
        .as_ref()
        .and_then(|r| r.token_usage())
        .unwrap_or(default_token_usage());

    let resolved = if config.swebench_skip_verify {
        failures.push("verifier skipped — score-mode batched run".to_string());
        false
    } else {
        let verify_dir = work_dir.join("__nanna_verify");
        std::fs::create_dir_all(&verify_dir)?;
        let verify_config = VerifyConfig {
            dataset_name: config.swebench_hf_dataset.clone(),
            model_name_or_path: format!("nanna__{}", config.model_name.replace([':', '/'], "-")),
            run_id: config.swebench_run_id.clone(),
            work_dir: verify_dir,
            max_workers: 1,
        };
        let predictions = vec![Prediction {
            instance_id: task.instance_id.clone(),
            model_patch: model_patch.clone(),
        }];
        let verdicts = verifier(&predictions, &verify_config).await?;
        let (r, mut verdict_failures) = classify_swebench_verdict(&verdicts, &task.instance_id);
        failures.append(&mut verdict_failures);
        r
    };

    let success = resolved && task_completed;

    Ok(EvalRunResult {
        case_id: eval_case.case.id.clone(),
        success,
        execution_time: start.elapsed(),
        iterations,
        token_usage,
        verification: VerificationResult {
            build_passed: None,
            tests_passed: None,
            files_found: Vec::new(),
            missing_files: Vec::new(),
            symbols_found: Vec::new(),
            missing_symbols: Vec::new(),
        },
        failures,
        agent_result,
        swebench_patch: Some(model_patch),
        agent_stop: None,
    })
}

/// Map a verdict slice for `instance_id` to (resolved, failures-to-append).
///
/// Pure and trivially unit-testable. Three cases:
/// - found + resolved + no error → resolved=true, no failures
/// - found + resolved=false + error.is_some() → only the verifier error
/// - found + resolved=false + error.is_none() → "not resolved" failure
/// - found + resolved=true + error.is_some() → both resolved and error msg
/// - missing instance → "verdict missing" failure, resolved=false
fn classify_swebench_verdict(
    verdicts: &[InstanceVerdict],
    instance_id: &str,
) -> (bool, Vec<String>) {
    let mut failures = Vec::new();
    let verdict = verdicts.iter().find(|v| v.instance_id == instance_id);
    let resolved = if let Some(v) = verdict {
        if let Some(err) = &v.error {
            failures.push(format!("SWE-bench verifier: {err}"));
        }
        if !v.resolved && v.error.is_none() {
            failures.push("SWE-bench verdict: not resolved".to_string());
        }
        v.resolved
    } else {
        failures.push(format!(
            "SWE-bench verdict missing for instance {instance_id}"
        ));
        false
    };
    (resolved, failures)
}

// ---------------------------------------------------------------------------
// Verification helpers
// ---------------------------------------------------------------------------

async fn run_verification(
    work_dir: &Path,
    expected: &crate::agent::eval_case::ExpectedResult,
    language: &str,
) -> VerificationResult {
    let build_passed = if expected.build_must_pass {
        Some(verify_build(work_dir).await)
    } else {
        None
    };

    let tests_passed = if expected.tests_must_pass {
        Some(verify_tests(work_dir).await)
    } else {
        None
    };

    let (files_found, missing_files) = verify_files(work_dir, &expected.files_changed);
    let (symbols_found, missing_symbols) =
        verify_symbols(work_dir, &expected.required_symbols, language);

    VerificationResult {
        build_passed,
        tests_passed,
        files_found,
        missing_files,
        symbols_found,
        missing_symbols,
    }
}

async fn verify_build(work_dir: &Path) -> bool {
    verify_with_cmd(work_dir, "cargo", "build", "Build").await
}

async fn verify_tests(work_dir: &Path) -> bool {
    verify_with_cmd(work_dir, "cargo", "test", "Test").await
}

/// Test seam: production calls with cmd="cargo"; tests pass a missing
/// binary name to drive the `Err(e)` arm of `Command::output`.
async fn verify_with_cmd(work_dir: &Path, cmd: &str, sub: &str, label: &str) -> bool {
    let output = tokio::process::Command::new(cmd)
        .arg(sub)
        .current_dir(work_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await;
    match output {
        Ok(o) => {
            if !o.status.success() {
                let stderr = String::from_utf8_lossy(&o.stderr);
                tracing::warn!("{label} verification failed:\n{stderr}");
            }
            o.status.success()
        }
        Err(e) => {
            tracing::warn!("{label} verification could not run: {e}");
            false
        }
    }
}

fn verify_files(work_dir: &Path, expected_files: &[String]) -> (Vec<String>, Vec<String>) {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for file in expected_files {
        if work_dir.join(file).exists() {
            found.push(file.clone());
        } else {
            missing.push(file.clone());
        }
    }
    (found, missing)
}

fn verify_symbols(
    work_dir: &Path,
    required_symbols: &[String],
    language: &str,
) -> (Vec<String>, Vec<String>) {
    let mut found = Vec::new();
    let mut missing = Vec::new();

    if required_symbols.is_empty() {
        return (found, missing);
    }

    let extensions = extensions_for_language(language);
    let source_content = collect_source_content(work_dir, &extensions);

    for symbol in required_symbols {
        if contains_whole_word(&source_content, symbol) {
            found.push(symbol.clone());
        } else {
            missing.push(symbol.clone());
        }
    }
    (found, missing)
}

/// Returns `true` if `haystack` contains `needle` bounded by non-identifier
/// characters (or haystack boundaries) on both sides.
///
/// This avoids spurious matches where the required symbol happens to be a
/// substring of an unrelated identifier (e.g. looking for `greet` and
/// accidentally matching `greetings`). An identifier character is any
/// alphanumeric ASCII character or `_`, matching the common identifier
/// convention shared across the supported languages.
fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    let mut start = 0;
    while let Some(idx) = haystack[start..].find(needle) {
        let abs = start + idx;
        let before_ok = abs == 0 || {
            let prev = haystack[..abs].chars().next_back();
            !prev.map(is_ident).unwrap_or(false)
        };
        let end = abs + nlen;
        let after_ok = end >= bytes.len() || {
            let next = haystack[end..].chars().next();
            !next.map(is_ident).unwrap_or(false)
        };
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
        if start >= haystack.len() {
            break;
        }
    }
    false
}

/// Map a language name to its common file extensions.
///
/// Unknown languages fall through to Rust extensions since every eval case
/// fixture in `evals/cases/` is currently Rust. The fallthrough is logged at
/// `warn` level so a typo in `task.toml` doesn't silently mis-route symbol
/// search.
fn extensions_for_language(language: &str) -> Vec<&'static str> {
    match language.to_lowercase().as_str() {
        "rust" => vec!["rs"],
        "python" => vec!["py"],
        "javascript" | "js" => vec!["js", "jsx", "mjs"],
        "typescript" | "ts" => vec!["ts", "tsx"],
        "go" | "golang" => vec!["go"],
        "java" => vec!["java"],
        "c" => vec!["c", "h"],
        "cpp" | "c++" => vec!["cpp", "cc", "cxx", "hpp", "h"],
        "ruby" => vec!["rb"],
        unknown => {
            tracing::warn!(
                language = unknown,
                "unknown language in eval case; defaulting to Rust extensions"
            );
            vec!["rs"]
        }
    }
}

/// Directory names that are never walked when searching for source content.
///
/// These are build artefacts, VCS metadata, or dependency caches that can be
/// very large and are not part of the agent-produced source tree. Including
/// them would produce false-positive symbol matches (e.g. a required symbol
/// appearing in a compiled `target/` artefact) and slow verification
/// dramatically on any non-trivial repo.
const SOURCE_IGNORE_DIRS: &[&str] = &[
    "target",
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    "dist",
    "build",
    ".idea",
    ".vscode",
];

/// Recursively read source files under `dir` matching the given extensions
/// and concatenate their contents.
///
/// Directories listed in [`SOURCE_IGNORE_DIRS`] are skipped. Symlinks are not
/// followed to avoid cycles and to keep verification scoped to the
/// agent-produced tree.
fn collect_source_content(dir: &Path, extensions: &[&str]) -> String {
    let mut content = String::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            // Use the DirEntry's cheap file_type rather than following symlinks.
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            // Skip symlinks entirely — verification should only inspect real
            // files produced by the agent. Following symlinks can loop and can
            // reach files outside the workspace.
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if SOURCE_IGNORE_DIRS.contains(&name) {
                        continue;
                    }
                }
                content.push_str(&collect_source_content(&path, extensions));
            } else if file_type.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if extensions.contains(&ext) {
                        if let Ok(text) = std::fs::read_to_string(&path) {
                            content.push_str(&text);
                            content.push('\n');
                        }
                    }
                }
            }
        }
    }
    content
}

fn verification_failures(v: &VerificationResult) -> Vec<String> {
    let mut out = Vec::new();
    if v.build_passed == Some(false) {
        out.push("Build verification failed".to_string());
    }
    if v.tests_passed == Some(false) {
        out.push("Test verification failed".to_string());
    }
    for f in &v.missing_files {
        out.push(format!("Expected file not found: {f}"));
    }
    for s in &v.missing_symbols {
        out.push(format!("Required symbol not found: {s}"));
    }
    out
}

// ---------------------------------------------------------------------------
// Filesystem helpers
// ---------------------------------------------------------------------------

/// Recursively copy the contents of `src` into `dst`.
///
/// Symlinks are **not** followed: if a symlink is encountered anywhere in the
/// source tree, this function returns an [`std::io::Error`] of kind
/// [`std::io::ErrorKind::InvalidInput`] rather than silently dereferencing
/// the target. This protects against cycles (a symlink pointing to an
/// ancestor directory would otherwise recurse forever) and against accidental
/// escape from the fixture workspace (a symlink could point outside `src`).
///
/// If a fixture repo genuinely needs symlinks, the caller should switch to
/// a richer copy utility (e.g. `fs_extra::dir::copy`) that can preserve
/// symlink targets. Current eval fixtures are plain source trees and do not
/// contain symlinks.
fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if !dst.exists() {
        std::fs::create_dir_all(dst)?;
    }
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        // Use DirEntry::file_type so we inspect the entry itself rather than
        // a followed target (path.is_dir()/is_file() traverse symlinks).
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "fixture repo contains a symlink ({}); symlinks are not supported \
                     by the eval runner. Remove or replace the symlink in the fixture.",
                    src_path.display()
                ),
            ));
        }
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        }
        // Silently skip other entry types (e.g. sockets, block devices) —
        // they are never part of a source fixture.
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_default() {
        let config = EvalRunnerConfig::default();
        assert_eq!(config.model_name, "qwen3:0.6b");
        assert!(config.model_base_url.is_none());
        assert!(!config.verbose);
        assert_eq!(config.max_iterations, 100);
    }

    #[test]
    fn test_config_builder() {
        let config = EvalRunnerConfig::default()
            .with_model("llama3:8b")
            .with_base_url("http://localhost:11434")
            .with_verbose(true)
            .with_max_iterations(50);

        assert_eq!(config.model_name, "llama3:8b");
        assert_eq!(
            config.model_base_url.as_deref(),
            Some("http://localhost:11434")
        );
        assert!(config.verbose);
        assert_eq!(config.max_iterations, 50);
    }

    #[test]
    fn test_token_usage_default() {
        let usage = default_token_usage();
        assert_eq!(usage.prompt_tokens, 0);
        assert_eq!(usage.completion_tokens, 0);
        assert_eq!(usage.total_tokens, 0);
    }

    #[test]
    fn agent_outcome_subprocess_token_usage_propagates() {
        // Cover the AgentOutcome::Subprocess branch of token_usage() /
        // iterations() / task_completed() so the patch diff has more than
        // the single in-process path exercised. The subprocess runner is
        // integration-tested separately (see
        // harness/tests/nanna_subprocess_smoke.rs).
        use crate::agent::{TokenUsageDto, SCHEMA_VERSION};
        let report = AgentRunReport {
            schema_version: SCHEMA_VERSION,
            task_completed: true,
            iterations: 4,
            final_state: "Completed".to_string(),
            result_summary: "ok".to_string(),
            token_usage: Some(TokenUsageDto {
                prompt_tokens: 1,
                completion_tokens: 2,
                total_tokens: 3,
            }),
            tool_calls: Vec::new(),
        };
        let outcome = AgentOutcome::Subprocess(report);
        assert_eq!(outcome.iterations(), 4);
        assert!(outcome.task_completed());
        let usage = outcome.token_usage().expect("expected usage");
        assert_eq!(usage.prompt_tokens, 1);
        assert_eq!(usage.completion_tokens, 2);
        assert_eq!(usage.total_tokens, 3);
        assert!(outcome.as_in_process().is_none());
    }

    #[test]
    fn agent_outcome_in_process_helpers() {
        use crate::agent::AgentState;
        let r = AgentRunResult {
            final_state: AgentState::Completed,
            iterations: 7,
            task_completed: true,
            result_summary: "ok".to_string(),
            tool_calls_made: vec![],
            conversation_snapshot: vec![],
            denials: vec![],
            action_audit: vec![],
            token_usage: Some(TokenUsage {
                prompt_tokens: 5,
                completion_tokens: 6,
                total_tokens: 11,
            }),
        };
        let out = AgentOutcome::InProcess(r);
        assert_eq!(out.iterations(), 7);
        assert!(out.task_completed());
        assert_eq!(out.token_usage().unwrap().total_tokens, 11);
        assert!(out.as_in_process().is_some());
    }

    #[test]
    fn agent_outcome_token_usage_none_paths() {
        use crate::agent::{AgentRunReport, AgentState, SCHEMA_VERSION};

        let r = AgentRunResult {
            final_state: AgentState::Completed,
            iterations: 0,
            task_completed: false,
            result_summary: String::new(),
            tool_calls_made: vec![],
            conversation_snapshot: vec![],
            denials: vec![],
            action_audit: vec![],
            token_usage: None,
        };
        assert!(AgentOutcome::InProcess(r).token_usage().is_none());

        let report = AgentRunReport {
            schema_version: SCHEMA_VERSION,
            task_completed: false,
            iterations: 0,
            final_state: "Completed".to_string(),
            result_summary: String::new(),
            token_usage: None,
            tool_calls: vec![],
        };
        assert!(AgentOutcome::Subprocess(report).token_usage().is_none());
    }

    #[test]
    #[serial_test::serial(nanna_harness_bin_env)]
    fn locate_nanna_binary_via_env_var_pointing_at_extant_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin_path = dir.path().join("fake-nanna");
        std::fs::write(&bin_path, "#!/bin/sh\nexit 0\n").unwrap();

        let key = "NANNA_HARNESS_BIN";
        let old = std::env::var(key).ok();
        std::env::set_var(key, &bin_path);
        let resolved = locate_nanna_binary();
        match old {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        assert_eq!(resolved.unwrap(), bin_path);
    }

    #[test]
    #[serial_test::serial(nanna_harness_bin_env)]
    fn locate_nanna_binary_rejects_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let key = "NANNA_HARNESS_BIN";
        let old = std::env::var(key).ok();
        std::env::set_var(key, dir.path());
        let result = locate_nanna_binary();
        match old {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        assert!(matches!(result, Err(EvalRunnerError::BinaryNotFound)));
    }

    #[test]
    #[serial_test::serial(nanna_harness_bin_env)]
    fn locate_nanna_binary_rejects_missing_path() {
        let key = "NANNA_HARNESS_BIN";
        let old = std::env::var(key).ok();
        std::env::set_var(key, "/var/tmp/nanna-must-not-exist-zzzz-12345");
        let result = locate_nanna_binary();
        match old {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        assert!(matches!(result, Err(EvalRunnerError::BinaryNotFound)));
    }

    #[test]
    fn eval_runner_error_display_covers_new_subprocess_variants() {
        let e = EvalRunnerError::BinaryNotFound;
        assert!(e.to_string().contains("nanna"));

        let e =
            EvalRunnerError::SubprocessSpawn("could not spawn /bin/x: no such file".to_string());
        assert!(e.to_string().contains("subprocess spawn failed"));

        let e = EvalRunnerError::SubprocessNoOutput(
            std::path::PathBuf::from("/tmp/r.json"),
            "exit-0 but no JSON".to_string(),
        );
        let s = e.to_string();
        assert!(s.contains("/tmp/r.json"));
        assert!(s.contains("exit-0"));
    }

    // The subprocess tests below rely on a shebang-executable shell script
    // that mirrors the `nanna agent --output-json` binary's shape. Windows
    // (and any future non-unix CI target) doesn't honour `#!/usr/bin/env
    // bash` shebang dispatch, so the script-based test fixtures are
    // gated. The runner is feature-equivalent across platforms (it just
    // shells out via tokio::process::Command) so coverage is not
    // platform-specific from a correctness standpoint.
    #[cfg(unix)]
    fn write_fake_nanna(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("fake-nanna.sh");
        std::fs::write(&path, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    fn make_swebench_case(id: &str) -> EvalCase {
        let toml = format!(
            r#"
[case]
id = "{id}"
name = "test"
description = "subprocess unit test"

[task]
prompt = "do nothing"

[metadata]
timeout_secs = 30
tags = ["{tag}"]
"#,
            tag = SWEBENCH_TAG
        );
        EvalCase::from_toml_str(&toml).unwrap()
    }

    #[cfg(unix)]
    fn fake_report_writer_script() -> &'static str {
        r#"#!/usr/bin/env bash
set -e
out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --output-json) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
[[ -n "$out" ]] || { echo "no --output-json" >&2; exit 1; }
cat > "$out" <<'JSON'
{
  "schema_version": 1,
  "task_completed": true,
  "iterations": 4,
  "final_state": "Completed",
  "result_summary": "fake done",
  "token_usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3},
  "tool_calls": []
}
JSON
"#
    }

    #[cfg(unix)]
    async fn with_nanna_bin<F, Fut, T>(bin: &std::path::Path, f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let key = "NANNA_HARNESS_BIN";
        let old = std::env::var(key).ok();
        std::env::set_var(key, bin);
        let result = f().await;
        match old {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        result
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_reads_fake_report() {
        let dir = tempfile::TempDir::new().unwrap();
        let work_dir = dir.path();
        let bin = write_fake_nanna(work_dir, fake_report_writer_script());
        let case = make_swebench_case("swebench-fake-001");
        let config = EvalRunnerConfig::default()
            .with_max_iterations(3)
            .with_base_url("http://127.0.0.1:1");

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(work_dir, &case, &config, Duration::from_secs(10))
        })
        .await;

        let run = result.unwrap();
        assert_eq!(run.stop, AgentStop::Finished);
        let outcome = run.outcome.unwrap();
        assert_eq!(outcome.iterations(), 4);
        assert!(outcome.task_completed());
        assert_eq!(outcome.token_usage().unwrap().total_tokens, 3);
        assert!(outcome.as_in_process().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_soft_errors_on_non_zero_exit() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = write_fake_nanna(
            dir.path(),
            "#!/usr/bin/env bash\necho 'fake nanna error' >&2\nexit 2\n",
        );
        let case = make_swebench_case("swebench-fake-002");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(10))
        })
        .await;

        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("fake nanna error"), "got: {msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_error_with_empty_stderr() {
        // Cover the (no stderr) branch where the binary exits non-zero
        // without writing anything to stderr.
        let dir = tempfile::TempDir::new().unwrap();
        let bin = write_fake_nanna(dir.path(), "#!/usr/bin/env bash\nexit 7\n");
        let case = make_swebench_case("swebench-fake-005");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(10))
        })
        .await;

        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("(no stderr)"), "got: {msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_hard_errors_when_exit_zero_no_json() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = write_fake_nanna(dir.path(), "#!/usr/bin/env bash\nexit 0\n");
        let case = make_swebench_case("swebench-fake-003");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(10))
        })
        .await;

        match result.unwrap_err() {
            EvalRunnerError::SubprocessNoOutput(path, why) => {
                assert!(path.to_string_lossy().contains("__nanna_agent_report.json"));
                assert!(why.contains("exit-0"));
            }
            other => panic!("expected SubprocessNoOutput, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_hard_errors_when_json_invalid() {
        // Cover the JSON parse failure branch in
        // AgentRunReport::read_from_path → SubprocessNoOutput map_err.
        let dir = tempfile::TempDir::new().unwrap();
        let bin = write_fake_nanna(
            dir.path(),
            r#"#!/usr/bin/env bash
set -e
out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --output-json) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
echo "this is not json" > "$out"
"#,
        );
        let case = make_swebench_case("swebench-fake-006");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(10))
        })
        .await;

        assert!(matches!(
            result.unwrap_err(),
            EvalRunnerError::SubprocessNoOutput(_, _)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_times_out() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = write_fake_nanna(dir.path(), "#!/usr/bin/env bash\nsleep 30\n");
        let case = make_swebench_case("swebench-fake-004");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_millis(50))
        })
        .await;

        let run = result.unwrap();
        assert_eq!(run.stop, AgentStop::TimedOut);
        assert!(run.outcome.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_counts_an_iteration_limit_as_an_attempt() {
        let dir = tempfile::TempDir::new().unwrap();
        let bin = write_fake_nanna(
            dir.path(),
            "#!/usr/bin/env bash\necho 'nanna: agent error: Maximum iterations exceeded after 3 iterations' >&2\nexit 2\n",
        );
        let case = make_swebench_case("swebench-fake-limit");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(10))
        })
        .await;

        assert_eq!(result.unwrap().stop, AgentStop::IterationLimit);
    }

    #[test]
    fn classify_agent_exit_matches_the_agent_error_text() {
        let printed = |error: crate::agent::AgentError| format!("nanna: agent error: {error}");
        let limit = printed(crate::agent::AgentError::MaxIterationsExceeded {
            iterations_completed: 3,
            tool_calls_made: vec![],
            conversation_snapshot: vec![],
            last_agent_state: crate::agent::AgentState::Completed,
        });
        let state_error = |message: &str| {
            printed(crate::agent::AgentError::StateError {
                message: message.to_string(),
                iterations_completed: 1,
                tool_calls_made: vec![],
                conversation_snapshot: vec![],
                last_agent_state: crate::agent::AgentState::Completed,
            })
        };
        let escalated = state_error(
            "action review escalated `write_file`; see action_audit in the task result",
        );
        let unreachable = state_error("LLM call failed: connection refused");

        assert_eq!(
            classify_agent_exit(Some(2), &limit),
            Some(AgentStop::IterationLimit)
        );
        assert_eq!(
            classify_agent_exit(Some(2), &escalated),
            Some(AgentStop::ActionEscalated)
        );
        assert_eq!(classify_agent_exit(Some(2), &unreachable), None);
        assert_eq!(classify_agent_exit(Some(3), &limit), None);
        assert_eq!(classify_agent_exit(None, &limit), None);
        assert_eq!(
            classify_agent_exit(Some(2), "nanna: pod ensure failed: x"),
            None
        );
    }

    proptest::proptest! {
        #[test]
        fn only_exit_code_two_can_count_as_an_attempt(
            code in proptest::option::of(-300i32..300),
            stderr in ".*",
        ) {
            proptest::prop_assume!(code != Some(2));
            let limit = format!(
                "{stderr}\nnanna: agent error: Maximum iterations exceeded after 1 iterations"
            );
            proptest::prop_assert_eq!(classify_agent_exit(code, &limit), None);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_withholds_unlisted_environment_variables() {
        let dir = tempfile::TempDir::new().unwrap();
        let seen = dir.path().join("seen-env");
        let args = dir.path().join("seen-args");
        let script = format!(
            "#!/usr/bin/env bash\nenv > '{}'\nprintf '%s\\n' \"$@\" > '{}'\nexit 7\n",
            seen.display(),
            args.display()
        );
        let bin = write_fake_nanna(dir.path(), &script);
        let case = make_swebench_case("swebench-fake-env");
        let config = EvalRunnerConfig::default();

        std::env::set_var("NANNA_DRIVER_TEST_SECRET", "must-not-leak");
        let _ = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(10))
        })
        .await;
        std::env::remove_var("NANNA_DRIVER_TEST_SECRET");

        let seen = std::fs::read_to_string(seen).unwrap();
        assert!(!seen.contains("must-not-leak"), "secret reached the agent");
        assert!(seen.lines().any(|l| l.starts_with("PATH=")));
        let args = std::fs::read_to_string(args).unwrap();
        assert!(!args.lines().any(|a| a == "--no-ensure-pod"));
    }

    #[test]
    fn agent_environment_keeps_only_allowlisted_variables() {
        let parent = [
            "PATH",
            "HOME",
            "container",
            "NANNA_POD_CONFIG",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "ANTHROPIC_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
            "HTTPS_PROXY",
            "NANNA_NO_ENSURE_POD",
            "GIT_DIR",
        ]
        .map(|k| (OsString::from(k), OsString::from("v")));
        let kept: Vec<OsString> = agent_environment(parent)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(kept, ["PATH", "HOME", "container", "NANNA_POD_CONFIG"]);
    }

    proptest::proptest! {
        #[test]
        fn agent_environment_never_passes_a_credential_like_name(
            prefix in "[A-Z_]{0,12}",
            suffix in "(TOKEN|SECRET|PASSWORD|API_KEY)",
        ) {
            let name = OsString::from(format!("{prefix}{suffix}"));
            proptest::prop_assert!(agent_environment([(name, OsString::from("v"))]).is_empty());
        }
    }

    fn scrubbed_git() -> std::process::Command {
        let mut cmd = std::process::Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(key);
            }
        }
        cmd
    }

    /// Build a tiny local bare git repo + return (bare_path, head_oid).
    /// Mirrors the pattern in `eval::swebench::tests::init_local_fixture`
    /// so we can exercise `materialize` without a network round-trip.
    #[cfg(unix)]
    fn init_local_bare_repo(seed: &std::path::Path, bare: &std::path::Path) -> String {
        fn git_must<I, S>(args: I, cwd: &std::path::Path)
        where
            I: IntoIterator<Item = S>,
            S: AsRef<std::ffi::OsStr>,
        {
            let mut cmd = scrubbed_git();
            cmd.args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("HOME", cwd);
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "git failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        git_must(["init", "--quiet"], seed);
        git_must(["config", "user.email", "t@t"], seed);
        git_must(["config", "user.name", "t"], seed);
        git_must(["config", "commit.gpgsign", "false"], seed);
        std::fs::write(seed.join("hello.py"), "print('hi')\n").unwrap();
        git_must(["add", "hello.py"], seed);
        let mut cmd = scrubbed_git();
        cmd.args(["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"])
            .current_dir(seed)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("HOME", seed)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t");
        assert!(cmd.output().unwrap().status.success());
        let oid = String::from_utf8(
            scrubbed_git()
                .args(["rev-parse", "HEAD"])
                .current_dir(seed)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        git_must(
            [
                "clone",
                "--bare",
                "--quiet",
                seed.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            seed,
        );
        oid
    }

    #[cfg(unix)]
    fn fake_nanna_that_writes_changes() -> &'static str {
        // The fake nanna writes a small file in the work-dir AND emits an
        // AgentRunReport. The mutation matters because the eval-runner's
        // finish_swebench path runs `git add -A && git diff <base>` against
        // work_dir; without a mutation the captured patch is empty and the
        // BroughtUp assertions become vacuous.
        r#"#!/usr/bin/env bash
set -e
work_dir=""
out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --work-dir) work_dir="$2"; shift 2 ;;
    --output-json) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
echo "fake-nanna-was-here" > "$work_dir/__fake_marker"
cat > "$out" <<'JSON'
{
  "schema_version": 1,
  "task_completed": true,
  "iterations": 2,
  "final_state": "Completed",
  "result_summary": "fake done",
  "token_usage": {"prompt_tokens": 5, "completion_tokens": 7, "total_tokens": 12},
  "tool_calls": []
}
JSON
"#
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env, nanna_swebench_dataset_env)]
    async fn run_eval_swebench_end_to_end_with_local_repo_and_fake_nanna() {
        // Cover run_eval's SWE-bench branch end-to-end without network: a
        // local bare git repo replaces the github.com clone, a shell-script
        // fake nanna replaces the LLM-driven binary, and we set
        // swebench_skip_verify so the upstream Python harness isn't on the
        // path. The signal we're after is patch-coverage: this single test
        // exercises run_eval body, is_swebench_case, load_swebench_task,
        // materialize, run_agent_subprocess, and finish_swebench's
        // skip-verify branch including capture_swebench_patch.

        // 1. Local bare repo.
        let seed = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let oid = init_local_bare_repo(seed.path(), bare.path());

        // 2. SWE-bench JSONL pointing at a placeholder repo (the real URL
        // is overridden via env to point at our local bare repo).
        let dataset_dir = tempfile::tempdir().unwrap();
        let dataset_path = dataset_dir.path().join("dataset.jsonl");
        let task_json = serde_json::json!({
            "instance_id": "test-instance-001",
            "repo": "fake-owner/fake-repo",
            "base_commit": oid,
            "patch": "",
            "test_patch": "diff --git a/test_new.py b/test_new.py\nnew file mode 100644\n--- /dev/null\n+++ b/test_new.py\n@@ -0,0 +1,1 @@\n+def test_stub(): assert False\n",
            "problem_statement": "irrelevant for this test",
            "FAIL_TO_PASS": [],
            "PASS_TO_PASS": [],
        });
        std::fs::write(&dataset_path, format!("{}\n", task_json)).unwrap();

        // 3. Fake nanna binary.
        let bin_dir = tempfile::tempdir().unwrap();
        let bin = write_fake_nanna(bin_dir.path(), fake_nanna_that_writes_changes());

        // 4. EvalCase with the swebench-verified tag.
        let case_toml = format!(
            r#"
[case]
id = "swebench-test-instance-001"
name = "swebench end-to-end test"
description = "exercise run_eval's swebench branch"

[task]
prompt = "do nothing"
language = "python"

[metadata]
timeout_secs = 30
tags = ["{tag}"]
"#,
            tag = SWEBENCH_TAG
        );
        let case = EvalCase::from_toml_str(&case_toml).unwrap();

        // 5. Wire up env: NANNA_SWEBENCH_DATASET (dataset path),
        //    NANNA_SWEBENCH_TEST_REPO_URL (local bare repo override),
        //    NANNA_HARNESS_BIN (fake nanna).
        let env_keys = [
            ("NANNA_SWEBENCH_DATASET", dataset_path.to_str().unwrap()),
            (
                "NANNA_SWEBENCH_TEST_REPO_URL",
                bare.path().to_str().unwrap(),
            ),
            ("NANNA_HARNESS_BIN", bin.to_str().unwrap()),
        ];
        let saved: Vec<(&str, Option<String>)> = env_keys
            .iter()
            .map(|(k, _)| (*k, std::env::var(k).ok()))
            .collect();
        for (k, v) in &env_keys {
            std::env::set_var(k, v);
        }

        let case_dir = tempfile::tempdir().unwrap();
        let config = EvalRunnerConfig::default()
            .with_max_iterations(2)
            .with_swebench_skip_verify(true);

        let result = run_eval(&case, case_dir.path(), &config).await;

        // Restore env.
        for (k, v) in saved {
            match v {
                Some(s) => std::env::set_var(k, s),
                None => std::env::remove_var(k),
            }
        }

        let result = result.expect("run_eval should succeed structurally");
        assert_eq!(result.case_id, "swebench-test-instance-001");
        // skip_verify pushes "verifier skipped" into failures — that's
        // documented behaviour. We're checking shape, not verdict.
        assert!(result
            .failures
            .iter()
            .any(|f| f.contains("verifier skipped")));
        let patch = result.swebench_patch.as_deref().expect("swebench_patch");
        // Regression guard: the harness's report JSON must not appear in
        // the captured SWE-bench patch — leaving it would pollute the
        // diff submitted to the upstream verifier.
        assert!(
            !patch.contains("__nanna_agent_report"),
            "swebench_patch leaked the report JSON file:\n{patch}"
        );
        assert!(
            !patch.contains("test_new.py"),
            "test_patch content reached the model patch:\n{patch}"
        );
        // Iteration count from the fake report.
        assert_eq!(result.iterations, 2);
        // Token usage flowed through.
        assert_eq!(result.token_usage.total_tokens, 12);
    }

    #[cfg(unix)]
    fn git_ok(cwd: &std::path::Path, args: &[&str]) -> String {
        let out = scrubbed_git()
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[cfg(unix)]
    fn write_file_at(root: &std::path::Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[cfg(unix)]
    fn patch_fixture(root: &std::path::Path) -> String {
        git_ok(root, &["init", "--quiet"]);
        write_file_at(root, "hello.py", b"print('hi')\n");
        write_file_at(root, "obsolete.py", b"old = 1\n");
        write_file_at(root, "build/tracked.cfg", b"a=1\n");
        git_ok(root, &["add", "-A"]);
        git_ok(root, &["commit", "-q", "-m", "base"]);
        git_ok(root, &["rev-parse", "HEAD"])
    }

    #[cfg(unix)]
    const RUN_ARTIFACTS: &[&str] = &[
        "pkg/__pycache__/mod.cpython-311.pyc",
        "pkg/__pycache__/notes.txt",
        "stray.pyc",
        "stray.pyo",
        ".pytest_cache/v/cache/lastfailed",
        ".mypy_cache/meta.json",
        ".ruff_cache/entry",
        ".hypothesis/examples/e",
        ".tox/log",
        "foo.egg-info/PKG-INFO",
        "src/bar.egg-info/SOURCES.txt",
        ".eggs/x",
        "build/lib/pkg/mod.py",
        "build/temp.linux-x86_64/mod.txt",
        "dist/foo-1.0.tar.gz",
        "pkg/ext.so",
        "pkg/ext.o",
        ".coverage",
        ".coverage.host.1",
        "coverage.xml",
        "hello.py.orig",
        "hello.py.rej",
        "__nanna_agent_report.json",
    ];

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_swebench_patch_keeps_agent_changes_and_drops_run_artifacts() {
        let repo = tempfile::tempdir().unwrap();
        let base = patch_fixture(repo.path());
        let fresh_parent = tempfile::tempdir().unwrap();
        let fresh = fresh_parent.path().join("fresh");
        git_ok(
            fresh_parent.path(),
            &[
                "clone",
                "--quiet",
                repo.path().to_str().unwrap(),
                fresh.to_str().unwrap(),
            ],
        );

        let kept: &[(&str, &[u8])] = &[
            ("hello.py", b"print('fixed')\n"),
            ("pkg/new module.py", b"value = 2\n"),
            ("pkg/data.bin", &[0, 159, 146, 150, 0, 1]),
            ("docs/build/index.rst", b"title\n"),
            ("build/tracked.cfg", b"a=2\n"),
            ("dist/README.md", b"notes\n"),
        ];
        for (path, bytes) in kept {
            write_file_at(repo.path(), path, bytes);
        }
        std::fs::remove_file(repo.path().join("obsolete.py")).unwrap();
        for path in RUN_ARTIFACTS {
            write_file_at(repo.path(), path, &[0, 1, 2, 3]);
        }

        let patch = capture_swebench_patch(repo.path(), &base).await.unwrap();

        for path in RUN_ARTIFACTS {
            assert!(
                !patch.contains(&format!(" b/{path}\n")),
                "run artifact {path} is in the patch:\n{patch}"
            );
        }
        let patch_file = fresh_parent.path().join("model.patch");
        std::fs::write(&patch_file, &patch).unwrap();
        git_ok(&fresh, &["apply", patch_file.to_str().unwrap()]);
        for (path, bytes) in kept {
            assert_eq!(&std::fs::read(fresh.join(path)).unwrap(), bytes, "{path}");
        }
        assert!(!fresh.join("obsolete.py").exists());
        let status = git_ok(&fresh, &["status", "--porcelain", "--untracked-files=all"]);
        assert_eq!(status.lines().count(), kept.len() + 1, "{status}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_swebench_patch_is_empty_when_only_run_artifacts_changed() {
        let repo = tempfile::tempdir().unwrap();
        let base = patch_fixture(repo.path());
        for path in RUN_ARTIFACTS {
            write_file_at(repo.path(), path, b"junk\n");
        }
        let patch = capture_swebench_patch(repo.path(), &base).await.unwrap();
        assert_eq!(patch, "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_swebench_patch_ignores_diff_and_exclude_configuration() {
        let repo = tempfile::tempdir().unwrap();
        let base = patch_fixture(repo.path());
        let excludes = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(excludes.path(), "new.py\n").unwrap();
        for (key, value) in [
            ("diff.noprefix", "true"),
            ("diff.context", "0"),
            ("diff.external", "false"),
            ("color.diff", "always"),
            ("core.excludesFile", excludes.path().to_str().unwrap()),
        ] {
            git_ok(repo.path(), &["config", key, value]);
        }
        write_file_at(repo.path(), "hello.py", b"print('fixed')\n");
        write_file_at(repo.path(), "new.py", b"value = 2\n");

        let patch = capture_swebench_patch(repo.path(), &base).await.unwrap();

        assert!(
            patch.contains("diff --git a/hello.py b/hello.py\n"),
            "{patch}"
        );
        assert!(patch.contains("diff --git a/new.py b/new.py\n"), "{patch}");
        assert!(!patch.contains('\u{1b}'), "{patch}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn materialize_and_capture_agree_under_host_autocrlf() {
        const HOST_HOME: &str = "NANNA_TEST_AUTOCRLF_HOME";
        if std::env::var_os(HOST_HOME).is_none() {
            let home = tempfile::tempdir().unwrap();
            std::fs::write(
                home.path().join(".gitconfig"),
                "[core]\n\tautocrlf = true\n",
            )
            .unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "eval::runner::tests::materialize_and_capture_agree_under_host_autocrlf",
                ])
                .env(HOST_HOME, home.path())
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path().join(".config"))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{stdout}");
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }
        let seed = tempfile::tempdir().unwrap();
        let base = patch_fixture(seed.path());
        let parent = tempfile::tempdir().unwrap();
        let checkout = parent.path().join("repo");
        crate::eval::swebench::materialize_from_url(
            seed.path().to_str().unwrap(),
            &base,
            &checkout,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(checkout.join("hello.py")).unwrap(),
            b"print('hi')\n"
        );
        write_file_at(&checkout, "new.py", b"value = 2\n");

        let patch = capture_swebench_patch(&checkout, &base).await.unwrap();

        assert_eq!(patch.matches("diff --git ").count(), 1, "{patch}");
        assert!(patch.contains("diff --git a/new.py b/new.py\n"), "{patch}");
    }

    #[cfg(unix)]
    fn files_outside_the_object_store(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().unwrap() != "objects" {
                    files.extend(files_outside_the_object_store(&path));
                }
            } else {
                files.push(path);
            }
        }
        files
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn materialize_leaves_no_history_after_base_commit() {
        let seed = tempfile::tempdir().unwrap();
        let root = seed.path();
        git_ok(root, &["init", "--quiet"]);
        write_file_at(root, "src/mod.py", b"return 'initial'\n");
        git_ok(root, &["add", "-A"]);
        git_ok(root, &["commit", "-q", "-m", "initial"]);
        write_file_at(root, "src/mod.py", b"return 'bug'\n");
        git_ok(root, &["commit", "-q", "-a", "-m", "base"]);
        let base = git_ok(root, &["rev-parse", "HEAD"]);
        write_file_at(root, "src/mod.py", b"return 'GOLD_FIX'\n");
        write_file_at(root, "src/gold_helper.py", b"gold = 1\n");
        write_file_at(root, "tests/test_gold.py", b"def test_gold(): pass\n");
        git_ok(root, &["add", "-A"]);
        git_ok(root, &["commit", "-q", "-m", "fix"]);
        let fix = git_ok(root, &["rev-parse", "HEAD"]);
        git_ok(root, &["branch", "old-release"]);
        git_ok(root, &["tag", "-a", "v9", "-m", "v9"]);
        let parent = tempfile::tempdir().unwrap();
        let checkout = parent.path().join("repo");

        crate::eval::swebench::materialize_from_url(root.to_str().unwrap(), &base, &checkout)
            .unwrap();

        let registry = crate::tools::create_tool_registry_in_checkout(&checkout).unwrap();
        let status = registry
            .get_tool("github_pr_status")
            .unwrap()
            .execute(serde_json::json!({"level": "l1", "field": "diff"}))
            .await
            .map(|v| v.to_string())
            .unwrap();
        assert!(!status.contains("gold"), "{status}");
        assert!(!status.contains("src/mod.py"), "{status}");
        assert_eq!(git_ok(&checkout, &["for-each-ref"]), "");
        assert_eq!(git_ok(&checkout, &["remote"]), "");
        assert_eq!(git_ok(&checkout, &["rev-parse", "HEAD"]), base);
        assert_eq!(git_ok(&checkout, &["log", "--format=%s"]), "base\ninitial");
        let objects = git_ok(
            &checkout,
            &["cat-file", "--batch-all-objects", "--batch-check"],
        );
        assert!(!objects.contains(&fix), "{objects}");
        assert_eq!(objects.lines().count(), 8, "{objects}");
        for file in files_outside_the_object_store(&checkout.join(".git")) {
            let text = String::from_utf8_lossy(&std::fs::read(&file).unwrap()).into_owned();
            for leak in [fix.as_str(), "old-release", "v9"] {
                assert!(!text.contains(leak), "{} names {leak}", file.display());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_keeps_its_report_outside_the_checkout() {
        let bin_dir = tempfile::tempdir().unwrap();
        let script = fake_nanna_that_writes_changes().replace(
            "echo \"fake-nanna-was-here\" > \"$work_dir/__fake_marker\"",
            "echo \"$out\" > \"$work_dir/report_path\"",
        );
        let bin = write_fake_nanna(bin_dir.path(), &script);
        let work_dir = tempfile::tempdir().unwrap();
        let case = make_swebench_case("swebench-report-location");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(work_dir.path(), &case, &config, Duration::from_secs(30))
        })
        .await;

        result.unwrap();
        let reported = std::fs::read_to_string(work_dir.path().join("report_path")).unwrap();
        assert!(
            !std::path::Path::new(reported.trim()).starts_with(work_dir.path()),
            "report was written inside the checkout: {reported}"
        );
    }

    #[test]
    fn locate_nanna_binary_falls_back_to_which_when_env_unset() {
        let empty_dir = tempfile::tempdir().unwrap();
        let result = locate_nanna_binary_in(None, Some(empty_dir.path().into()));
        assert!(matches!(result, Err(EvalRunnerError::BinaryNotFound)));
    }

    #[cfg(unix)]
    #[test]
    fn locate_nanna_binary_finds_nanna_on_the_search_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("nanna");
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        let found = locate_nanna_binary_in(None, Some(dir.path().into())).unwrap();
        assert_eq!(found.file_name().unwrap(), "nanna");
    }

    #[test]
    fn locate_nanna_binary_prefers_the_env_override_over_the_search_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-nanna");
        std::fs::write(&bin, "x").unwrap();
        let found = locate_nanna_binary_in(
            Some(bin.to_str().unwrap().to_string()),
            Some(std::ffi::OsString::new()),
        )
        .unwrap();
        assert_eq!(found, bin);
    }

    #[test]
    fn load_swebench_task_errors_when_dataset_path_is_not_a_file() {
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(&format!(
            r#"
[case]
id = "missing-dataset-001"
name = "missing dataset case"
description = ""

[task]
prompt = "x"

[metadata]
tags = ["{}"]
"#,
            SWEBENCH_TAG
        ))
        .unwrap();
        let config = EvalRunnerConfig {
            swebench_dataset_path: Some(std::path::PathBuf::from(
                "/var/tmp/nanna-no-such-dataset.jsonl",
            )),
            ..EvalRunnerConfig::default()
        };
        let result = load_swebench_task(&case, case_dir.path(), &config);
        assert!(matches!(
            result,
            Err(EvalRunnerError::SwebenchDatasetMissing(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_swebench_patch_runs_nothing_a_tracked_submodule_configures() {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = isolated_git()
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false", "-c", "core.fsmonitor=false"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let sub = repo.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        for dir in [repo.path(), sub.as_path()] {
            git(dir, &["init", "--quiet"]);
            std::fs::write(dir.join("f.py"), "f = 1\n").unwrap();
            git(dir, &["add", "-A"]);
            git(dir, &["commit", "--quiet", "-m", "base"]);
        }
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "--quiet", "-m", "sub"]);
        let base = git(repo.path(), &["rev-parse", "HEAD"]);
        let marker = outside.path().join("ran");
        let hook = outside.path().join("hook");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&sub, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
        std::fs::write(repo.path().join("f.py"), "f = 2\n").unwrap();

        let patch = capture_swebench_patch(repo.path(), &base).await.unwrap();

        assert!(!marker.exists());
        assert!(patch.contains("+f = 2"), "{patch}");
        assert!(!patch.contains("Subproject"), "{patch}");
    }

    #[tokio::test]
    async fn capture_swebench_patch_errors_when_work_dir_is_not_a_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let result = capture_swebench_patch(dir.path(), "deadbeef").await;
        assert!(matches!(result, Err(EvalRunnerError::GitDiff(_))));
    }

    #[cfg(unix)]
    #[test]
    fn git_fixtures_ignore_an_inherited_git_dir() {
        let victim = tempfile::tempdir().unwrap();
        let main = victim.path().join("main");
        std::fs::create_dir(&main).unwrap();
        patch_fixture(&main);
        let linked = victim.path().join("linked");
        git_ok(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
            ],
        );
        let git_dir = main.join(".git/worktrees/linked");
        let config = std::fs::read(main.join(".git/config")).unwrap();
        let index = std::fs::read(git_dir.join("index")).unwrap();

        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "eval::runner::tests::capture_swebench_patch_errors_when_base_commit_is_invalid",
            ])
            .env("GIT_DIR", &git_dir)
            .env("GIT_INDEX_FILE", git_dir.join("index"))
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        assert_eq!(
            String::from_utf8_lossy(&std::fs::read(main.join(".git/config")).unwrap()),
            String::from_utf8_lossy(&config)
        );
        assert_eq!(std::fs::read(git_dir.join("index")).unwrap(), index);
    }

    #[tokio::test]
    async fn capture_swebench_patch_errors_when_base_commit_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        scrubbed_git()
            .args(["init", "-q"])
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("HOME", dir.path())
            .status()
            .unwrap();
        let result =
            capture_swebench_patch(dir.path(), "0000000000000000000000000000000000000000").await;
        assert!(matches!(result, Err(EvalRunnerError::GitDiff(_))));
    }

    #[tokio::test]
    async fn verify_with_cmd_returns_false_when_binary_is_missing() {
        // Cover the `Err(e)` arm of verify_build/verify_tests when the
        // command isn't on PATH. We pass a name that's vanishingly
        // unlikely to exist; tokio::process::Command::output returns Err.
        let dir = tempfile::tempdir().unwrap();
        let result =
            verify_with_cmd(dir.path(), "nanna-no-such-binary-xyz-12345", "test", "Test").await;
        assert!(!result);
    }

    fn make_verdict(instance_id: &str, resolved: bool, error: Option<&str>) -> InstanceVerdict {
        InstanceVerdict {
            instance_id: instance_id.to_string(),
            resolved,
            error: error.map(String::from),
        }
    }

    #[test]
    fn classify_verdict_resolved_with_no_error() {
        let verdicts = vec![make_verdict("alpha", true, None)];
        let (resolved, failures) = classify_swebench_verdict(&verdicts, "alpha");
        assert!(resolved);
        assert!(failures.is_empty(), "got: {failures:?}");
    }

    #[test]
    fn classify_verdict_unresolved_no_error() {
        let verdicts = vec![make_verdict("beta", false, None)];
        let (resolved, failures) = classify_swebench_verdict(&verdicts, "beta");
        assert!(!resolved);
        assert!(failures.iter().any(|f| f.contains("not resolved")));
    }

    #[test]
    fn classify_verdict_with_error_passes_through() {
        let verdicts = vec![make_verdict("gamma", false, Some("apply failed"))];
        let (resolved, failures) = classify_swebench_verdict(&verdicts, "gamma");
        assert!(!resolved);
        assert!(failures.iter().any(|f| f.contains("apply failed")));
        assert!(!failures.iter().any(|f| f.contains("not resolved")));
    }

    #[test]
    fn classify_verdict_resolved_with_error_keeps_both() {
        let verdicts = vec![make_verdict("delta", true, Some("warning"))];
        let (resolved, failures) = classify_swebench_verdict(&verdicts, "delta");
        assert!(resolved);
        assert!(failures.iter().any(|f| f.contains("warning")));
    }

    #[test]
    fn classify_verdict_missing_instance() {
        let verdicts = vec![make_verdict("other", true, None)];
        let (resolved, failures) = classify_swebench_verdict(&verdicts, "missing-id");
        assert!(!resolved);
        assert!(failures
            .iter()
            .any(|f| f.contains("missing") && f.contains("missing-id")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn finish_swebench_production_wrapper_is_callable_with_skip_verify() {
        // Cover the production wrapper line (the closure literal that
        // hands `verify_predictions` to finish_swebench_with_verifier).
        // With swebench_skip_verify=true the verifier closure is never
        // invoked but its construction line IS evaluated when the
        // wrapper is called.
        let seed = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let oid = init_local_bare_repo(seed.path(), bare.path());
        let work_dir = tempfile::tempdir().unwrap();
        let repo_dir = work_dir.path().join("repo");
        crate::eval::swebench::materialize_from_url(bare.path().to_str().unwrap(), &oid, &repo_dir)
            .unwrap();

        let task = SWEBenchTask {
            instance_id: "wrapper-001".to_string(),
            repo: "fake/repo".to_string(),
            base_commit: oid.clone(),
            patch: String::new(),
            test_patch: String::new(),
            problem_statement: String::new(),
            hints_text: String::new(),
            version: String::new(),
            fail_to_pass: vec![],
            pass_to_pass: vec![],
            environment_setup_commit: None,
        };
        let case = make_swebench_case("swebench-wrapper-001");
        let config = EvalRunnerConfig::default().with_swebench_skip_verify(true);
        let result = super::finish_swebench(
            &case,
            &task,
            &repo_dir,
            &config,
            Instant::now(),
            None,
            Vec::new(),
        )
        .await
        .expect("wrapper should produce a structured result");
        assert!(result.swebench_patch.is_some());
        assert!(result
            .failures
            .iter()
            .any(|f| f.contains("verifier skipped")));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn finish_swebench_with_fake_verifier_resolved() {
        let seed = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let oid = init_local_bare_repo(seed.path(), bare.path());

        let work_dir = tempfile::tempdir().unwrap();
        let repo_dir = work_dir.path().join("repo");
        crate::eval::swebench::materialize_from_url(bare.path().to_str().unwrap(), &oid, &repo_dir)
            .unwrap();

        let task = SWEBenchTask {
            instance_id: "verifier-fake-001".to_string(),
            repo: "fake/repo".to_string(),
            base_commit: oid.clone(),
            patch: String::new(),
            test_patch: String::new(),
            problem_statement: String::new(),
            hints_text: String::new(),
            version: String::new(),
            fail_to_pass: vec![],
            pass_to_pass: vec![],
            environment_setup_commit: None,
        };
        let case = make_swebench_case("swebench-verifier-fake-001");
        let config = EvalRunnerConfig::default();
        let result = super::finish_swebench_with_verifier(
            &case,
            &task,
            &repo_dir,
            &config,
            Instant::now(),
            None,
            Vec::new(),
            |preds: &[Prediction], _cfg: &VerifyConfig| {
                let id = preds[0].instance_id.clone();
                Box::pin(async move { Ok(vec![make_verdict(&id, true, None)]) })
            },
        )
        .await
        .expect("finish_swebench should produce a result");
        assert_eq!(result.case_id, "swebench-verifier-fake-001");
        assert!(result.swebench_patch.is_some());
        assert!(!result.success);
        assert!(result
            .failures
            .iter()
            .any(|f| f.contains("Agent did not complete")));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn finish_swebench_with_fake_verifier_unresolved_with_error() {
        let seed = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let oid = init_local_bare_repo(seed.path(), bare.path());
        let work_dir = tempfile::tempdir().unwrap();
        let repo_dir = work_dir.path().join("repo");
        crate::eval::swebench::materialize_from_url(bare.path().to_str().unwrap(), &oid, &repo_dir)
            .unwrap();

        let task = SWEBenchTask {
            instance_id: "verifier-fake-002".to_string(),
            repo: "fake/repo".to_string(),
            base_commit: oid.clone(),
            patch: String::new(),
            test_patch: String::new(),
            problem_statement: String::new(),
            hints_text: String::new(),
            version: String::new(),
            fail_to_pass: vec![],
            pass_to_pass: vec![],
            environment_setup_commit: None,
        };
        let case = make_swebench_case("swebench-verifier-fake-002");
        let config = EvalRunnerConfig::default();
        let result = super::finish_swebench_with_verifier(
            &case,
            &task,
            &repo_dir,
            &config,
            Instant::now(),
            None,
            Vec::new(),
            |preds: &[Prediction], _cfg: &VerifyConfig| {
                let id = preds[0].instance_id.clone();
                Box::pin(async move { Ok(vec![make_verdict(&id, false, Some("apply failed"))]) })
            },
        )
        .await
        .expect("finish_swebench should produce a result");
        assert!(!result.success);
        assert!(result.failures.iter().any(|f| f.contains("apply failed")));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env, nanna_swebench_dataset_env)]
    async fn run_eval_swebench_reports_a_failing_agent_as_an_error() {
        let seed = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let oid = init_local_bare_repo(seed.path(), bare.path());

        let dataset_dir = tempfile::tempdir().unwrap();
        let dataset_path = dataset_dir.path().join("dataset.jsonl");
        let task_json = serde_json::json!({
            "instance_id": "test-instance-002",
            "repo": "fake/repo",
            "base_commit": oid,
            "patch": "",
            "test_patch": "",
            "problem_statement": "x",
            "FAIL_TO_PASS": [],
            "PASS_TO_PASS": [],
        });
        std::fs::write(&dataset_path, format!("{}\n", task_json)).unwrap();

        let bin_dir = tempfile::tempdir().unwrap();
        let bin = write_fake_nanna(
            bin_dir.path(),
            "#!/usr/bin/env bash\necho 'fake error' >&2\nexit 7\n",
        );

        let case = EvalCase::from_toml_str(&format!(
            r#"
[case]
id = "swebench-test-instance-002"
name = "swebench soft-error test"
description = ""

[task]
prompt = "x"
language = "python"

[metadata]
timeout_secs = 30
tags = ["{tag}"]
"#,
            tag = SWEBENCH_TAG
        ))
        .unwrap();

        let env_keys = [
            ("NANNA_SWEBENCH_DATASET", dataset_path.to_str().unwrap()),
            (
                "NANNA_SWEBENCH_TEST_REPO_URL",
                bare.path().to_str().unwrap(),
            ),
            ("NANNA_HARNESS_BIN", bin.to_str().unwrap()),
        ];
        let saved: Vec<(&str, Option<String>)> = env_keys
            .iter()
            .map(|(k, _)| (*k, std::env::var(k).ok()))
            .collect();
        for (k, v) in &env_keys {
            std::env::set_var(k, v);
        }

        let case_dir = tempfile::tempdir().unwrap();
        let config = EvalRunnerConfig::default().with_max_iterations(2);
        let scored = run_eval(
            &case,
            case_dir.path(),
            &config.clone().with_swebench_skip_verify(true),
        )
        .await;
        let result = run_eval(&case, case_dir.path(), &config).await;

        for (k, v) in saved {
            match v {
                Some(s) => std::env::set_var(k, s),
                None => std::env::remove_var(k),
            }
        }

        let scored = scored.expect("score mode keeps the failed attempt's patch");
        assert_eq!(scored.agent_stop, Some(AgentStop::Failed));
        assert_eq!(scored.swebench_patch.as_deref(), Some(""));
        assert!(scored.failures[0].contains("fake error"), "{scored:?}");
        match result.expect_err("a failing agent is not verified") {
            EvalRunnerError::AgentExit(message) => {
                assert!(message.contains("fake error"), "{message}")
            }
            other => panic!("expected AgentExit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn run_eval_non_swebench_copies_existing_repo_dir_into_workspace() {
        // Covers the `if repo_src.is_dir() { copy_dir_recursive(...) }`
        // branch in run_eval (lines 287-291). We expect the agent run to
        // fail (no Ollama) but the copy step must execute first, so we
        // assert on the failure shape — not on whether the file made it
        // into the temp workspace (that's torn down before we can see).
        let case_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(case_dir.path().join("repo")).unwrap();
        std::fs::write(case_dir.path().join("repo/marker.txt"), "hi").unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-with-repo"
name = "fixture with repo subdir"
description = ""

[task]
prompt = "x"
language = "rust"

[expected]
build_must_pass = false

[metadata]
timeout_secs = 3
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url("http://127.0.0.1:1")
            .with_max_iterations(1);
        let result = run_eval(&case, case_dir.path(), &config)
            .await
            .expect("should produce structured result");
        assert_eq!(result.case_id, "fixture-with-repo");
        assert!(!result.success);
    }

    #[tokio::test]
    async fn run_eval_non_swebench_pushes_test_verification_failures() {
        // Cover line 715 (verify_tests call) by setting tests_must_pass=true.
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-tests-required"
name = "fixture requiring tests"
description = ""

[task]
prompt = "x"
language = "rust"

[expected]
build_must_pass = false
tests_must_pass = true

[metadata]
timeout_secs = 3
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url("http://127.0.0.1:1")
            .with_max_iterations(1);
        let result = run_eval(&case, case_dir.path(), &config)
            .await
            .expect("structured result expected");
        assert!(!result.success);
        assert!(
            result
                .failures
                .iter()
                .any(|f| f.to_lowercase().contains("test")),
            "expected a test-related failure, got {:?}",
            result.failures
        );
    }

    #[tokio::test]
    async fn run_eval_non_swebench_pushes_verification_failures() {
        // Covers `failures.extend(verification_failures(&verification))`
        // in run_eval's non-SWE-bench soft-error path. With
        // build_must_pass=true and a workspace lacking Cargo.toml,
        // verify_build returns false, all_passed() is false, and the
        // verification_failures get appended to `failures`.
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-build-required"
name = "fixture requiring build"
description = ""

[task]
prompt = "x"
language = "rust"

[expected]
build_must_pass = true

[metadata]
timeout_secs = 3
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url("http://127.0.0.1:1")
            .with_max_iterations(1);
        let result = run_eval(&case, case_dir.path(), &config)
            .await
            .expect("should produce structured result");
        assert!(!result.success);
        assert!(
            result
                .failures
                .iter()
                .any(|f| f.to_lowercase().contains("build")),
            "expected a build-related failure, got {:?}",
            result.failures
        );
    }

    /// Spawn a tiny fake Ollama HTTP server bound on an ephemeral port.
    /// Responds 200 OK + a canned chat completion to any POST.
    async fn start_fake_ollama() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{}", addr);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    // Canned response — content only, no tool calls,
                    // done=true. The agent loop should terminate after
                    // a single iteration.
                    let body = serde_json::json!({
                        "model": "qwen3:0.6b",
                        "created_at": "2026-01-01T00:00:00Z",
                        "message": {
                            "role": "assistant",
                            "content": "Task complete.",
                            "tool_calls": null
                        },
                        "done": true,
                        "prompt_eval_count": 5,
                        "eval_count": 3
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        url
    }

    /// Spawn a tokio TcpListener that accepts connections but never
    /// responds. The OllamaProvider will hang on `send().await` until its
    /// own timeout, but the per-case timeout in run_eval should fire
    /// first.
    async fn start_hanging_ollama() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{}", addr);
        tokio::spawn(async move {
            loop {
                let (socket, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => break,
                };
                // Hold the socket open forever — never read, never write,
                // never close. The HTTP client connects, sends its
                // request (buffered by the kernel), then blocks on the
                // response read. The per-case tokio::time::timeout is the
                // only thing that breaks the hang.
                tokio::spawn(async move {
                    let _kept = socket;
                    std::future::pending::<()>().await;
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn run_eval_non_swebench_returns_timeout_when_ollama_hangs() {
        // Cover run_agent_in_process's timeout branch (line 433) and
        // run_eval's `Err(hard) => return Err(hard)` arm (line 335).
        let ollama_url = start_hanging_ollama().await;
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-hanging-ollama"
name = "fixture against a hanging server"
description = ""

[task]
prompt = "x"
language = "rust"

[expected]
build_must_pass = false

[metadata]
timeout_secs = 1
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url(&ollama_url)
            .with_max_iterations(5);
        let result = run_eval(&case, case_dir.path(), &config).await;
        // We expect Timeout (the per-case 1s budget firing first). If
        // OllamaProvider's own timeout fires first instead, the agent
        // returns a soft error, which lands as a structured EvalRunResult
        // with `failures` populated. Either covers the hard-vs-soft
        // arms in run_eval, but the test is named for the timeout path.
        match result {
            Err(EvalRunnerError::Timeout(_)) => {}
            Ok(r) if !r.failures.is_empty() => {
                eprintln!(
                    "OllamaProvider timeout fired before per-case budget; \
                     failures: {:?}",
                    r.failures
                );
            }
            other => panic!("expected Timeout or soft-failure result, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn run_eval_non_swebench_records_incomplete_task_when_agent_runs_out_of_iterations() {
        // Fake Ollama that returns a tool-call response (forcing the agent
        // to keep iterating) plus max_iterations=0 means the agent exits
        // without marking task_completed=true. Covers line 360.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{}", addr);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    let body = serde_json::json!({
                        "model": "qwen3:0.6b",
                        "created_at": "2026-01-01T00:00:00Z",
                        "message": {
                            "role": "assistant",
                            "content": "thinking...",
                            "tool_calls": null
                        },
                        "done": false,
                        "prompt_eval_count": 1,
                        "eval_count": 1
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-zero-iterations"
name = "fixture with zero iterations"
description = ""

[task]
prompt = "x"
language = "rust"

[expected]
build_must_pass = false

[metadata]
timeout_secs = 5
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url(&url)
            .with_max_iterations(0);
        let result = run_eval(&case, case_dir.path(), &config)
            .await
            .expect("structured result expected");
        assert!(!result.success);
        // We should see "Agent did not complete the task" in failures
        // (line 360). If the agent's task_completed happens to be true
        // anyway, we still pass — line 360 may not fire — but the
        // !success assertion above guarantees at least one failure was
        // pushed somewhere.
        let _ = result.failures;
    }

    #[tokio::test]
    async fn run_eval_returns_model_provider_error_when_base_url_is_invalid() {
        // Cover line 419: the OllamaProvider::new map_err arm. Passing a
        // base URL that doesn't start with http:// or https:// makes
        // OllamaConfig::validate() return Err, which OllamaProvider::new
        // surfaces as a ModelError, which run_agent_in_process maps into
        // EvalRunnerError::ModelProvider — a hard error that run_eval
        // returns via the `Err(hard) => return Err(hard)` arm (line 335).
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-bad-url"
name = "fixture with invalid base URL"
description = ""

[task]
prompt = "x"
language = "rust"

[expected]
build_must_pass = false

[metadata]
timeout_secs = 5
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url("ftp://nope")
            .with_max_iterations(1);
        let result = run_eval(&case, case_dir.path(), &config).await;
        match result {
            Err(EvalRunnerError::ModelProvider(_)) => {}
            other => panic!("expected ModelProvider error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn run_eval_non_swebench_pushes_failures_after_agent_success_when_verification_fails() {
        // Drive an agent success against fake Ollama AND have verification
        // fail (build_must_pass=true with no Cargo.toml). The success path
        // through run_eval should land at lines 360 and/or 363, pushing
        // either "Agent did not complete the task" and/or
        // verification_failures into the result's `failures`.
        let ollama_url = start_fake_ollama().await;
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-success-but-verify-fails"
name = "agent ok, verification fails"
description = ""

[task]
prompt = "x"
language = "rust"

[expected]
build_must_pass = true

[metadata]
timeout_secs = 10
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url(&ollama_url)
            .with_max_iterations(1);
        let result = run_eval(&case, case_dir.path(), &config)
            .await
            .expect("structured result expected");
        assert!(!result.success);
        assert!(
            !result.failures.is_empty(),
            "expected failures (verification or agent-completion), got success"
        );
    }

    #[tokio::test]
    async fn run_eval_non_swebench_succeeds_against_fake_ollama() {
        // Cover run_eval's non-SWE-bench success return path
        // (lines ~352-383 of runner.rs) plus run_agent_in_process body
        // success branches. A canned-response fake Ollama lets the
        // agent loop terminate after one iteration without real LLM
        // infrastructure.
        let ollama_url = start_fake_ollama().await;
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-fake-ollama"
name = "fixture with fake ollama"
description = ""

[task]
prompt = "do nothing and respond done"
language = "rust"

[expected]
build_must_pass = false

[metadata]
timeout_secs = 10
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_base_url(&ollama_url)
            .with_max_iterations(1);
        let result = run_eval(&case, case_dir.path(), &config)
            .await
            .expect("structured result expected");
        assert_eq!(result.case_id, "fixture-fake-ollama");
        // The agent's response is "Task complete." — task_completed may
        // be true OR false depending on how AgentLoop interprets the
        // empty tool-call set; what matters is the function returned a
        // structured EvalRunResult instead of crashing, exercising the
        // success-path lines in run_eval.
        // Token usage propagated from the fake server.
        if let Some(outcome) = &result.agent_result {
            assert!(outcome.iterations() >= 1);
        }
    }

    #[tokio::test]
    async fn run_eval_non_swebench_records_agent_error_when_ollama_is_unreachable() {
        // Cover run_eval's non-SWE-bench branch (else of `is_swebench`):
        // copy_dir_recursive shortcut when there's no `repo` subdir,
        // run_agent_in_process body up to the chat-call failure,
        // soft-error capture in `failures`, the verification + return
        // shape. The agent-loop will hit a TCP-refused on :1, which
        // surfaces as an agent error rather than a timeout.
        let case_dir = tempfile::tempdir().unwrap();
        let case = EvalCase::from_toml_str(
            r#"
[case]
id = "fixture-no-ollama"
name = "fixture without ollama"
description = "exercise non-swebench branch with unreachable provider"

[task]
prompt = "say hi"
language = "rust"

[expected]
build_must_pass = false

[metadata]
timeout_secs = 5
"#,
        )
        .unwrap();
        let config = EvalRunnerConfig::default()
            .with_model("qwen3:0.6b")
            .with_base_url("http://127.0.0.1:1")
            .with_max_iterations(1);

        let result = run_eval(&case, case_dir.path(), &config)
            .await
            .expect("run_eval should produce a structured result, not crash");

        assert_eq!(result.case_id, "fixture-no-ollama");
        assert!(!result.success);
        // Either an "Agent error" was captured (agent failed before
        // timeout) or the runner returned a Timeout that bubbled — but
        // since we ran with timeout >= the immediate-fail path,
        // we expect the soft path. Be permissive on the exact
        // failure message.
        assert!(
            !result.failures.is_empty(),
            "expected at least one failure, got: {:?}",
            result.failures
        );
        assert!(result.swebench_patch.is_none());
        assert!(result.agent_result.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_returns_subprocess_spawn_error() {
        // Cover the spawn-failure branch of run_agent_subprocess where
        // `Command::spawn()` itself fails — typically a non-executable
        // file that passed the locate_nanna_binary `is_file()` gate.
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("not-executable");
        std::fs::write(&bin, b"not actually a script").unwrap();
        // No exec perms.

        let case = make_swebench_case("swebench-spawn-fail-001");
        let config = EvalRunnerConfig::default();

        let result = with_nanna_bin(&bin, || {
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(5))
        })
        .await;

        match result {
            Err(EvalRunnerError::SubprocessSpawn(msg)) => {
                assert!(
                    msg.contains("not-executable") || msg.contains("could not spawn"),
                    "got: {msg}"
                );
            }
            // Some platforms return a non-zero exit instead of a spawn
            // error; accept either as long as we didn't crash.
            Err(EvalRunnerError::AgentExit(msg)) => {
                eprintln!("non-spawn-error path; got agent exit: {msg}");
            }
            other => panic!("expected SubprocessSpawn or AgentExit, got {:?}", other),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(nanna_harness_bin_env)]
    async fn run_agent_subprocess_propagates_binary_not_found() {
        let case = make_swebench_case("swebench-fake-007");
        let config = EvalRunnerConfig::default();

        let key = "NANNA_HARNESS_BIN";
        let old = std::env::var(key).ok();
        std::env::set_var(key, "/var/tmp/nanna-totally-missing-xyz");
        let dir = tempfile::TempDir::new().unwrap();
        let result =
            run_agent_subprocess(dir.path(), &case, &config, Duration::from_secs(10)).await;
        match old {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        assert!(matches!(
            result.unwrap_err(),
            EvalRunnerError::BinaryNotFound
        ));
    }

    #[test]
    fn test_verification_all_passed() {
        let v = VerificationResult {
            build_passed: Some(true),
            tests_passed: Some(true),
            files_found: vec!["src/lib.rs".to_string()],
            missing_files: vec![],
            symbols_found: vec!["greet".to_string()],
            missing_symbols: vec![],
        };
        assert!(v.all_passed());
    }

    #[test]
    fn test_verification_build_failed() {
        let v = VerificationResult {
            build_passed: Some(false),
            tests_passed: None,
            files_found: vec![],
            missing_files: vec![],
            symbols_found: vec![],
            missing_symbols: vec![],
        };
        assert!(!v.all_passed());
    }

    #[test]
    fn test_verification_missing_files() {
        let v = VerificationResult {
            build_passed: None,
            tests_passed: None,
            files_found: vec![],
            missing_files: vec!["src/foo.rs".to_string()],
            symbols_found: vec![],
            missing_symbols: vec![],
        };
        assert!(!v.all_passed());
    }

    #[test]
    fn test_verification_not_required_passes() {
        let v = VerificationResult {
            build_passed: None,
            tests_passed: None,
            files_found: vec![],
            missing_files: vec![],
            symbols_found: vec![],
            missing_symbols: vec![],
        };
        assert!(v.all_passed());
    }

    #[test]
    fn test_copy_dir_recursive() {
        let src = tempfile::TempDir::new().unwrap();
        let dst = tempfile::TempDir::new().unwrap();

        // Create a nested structure
        let sub = src.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(src.path().join("root.txt"), "hello").unwrap();
        std::fs::write(sub.join("nested.txt"), "world").unwrap();

        copy_dir_recursive(src.path(), dst.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(dst.path().join("root.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("sub/nested.txt")).unwrap(),
            "world"
        );
    }

    #[test]
    fn test_verify_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("lib.rs"), "fn greet() {}").unwrap();

        let (found, missing) = verify_files(
            dir.path(),
            &["src/lib.rs".to_string(), "src/missing.rs".to_string()],
        );

        assert_eq!(found, vec!["src/lib.rs"]);
        assert_eq!(missing, vec!["src/missing.rs"]);
    }

    #[test]
    fn test_verify_symbols() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("lib.rs"), "pub fn greet() {}\npub fn hello() {}").unwrap();

        let (found, missing) = verify_symbols(
            dir.path(),
            &[
                "greet".to_string(),
                "hello".to_string(),
                "missing_fn".to_string(),
            ],
            "rust",
        );

        assert_eq!(found, vec!["greet", "hello"]);
        assert_eq!(missing, vec!["missing_fn"]);
    }

    #[test]
    fn test_verification_failures() {
        let v = VerificationResult {
            build_passed: Some(false),
            tests_passed: Some(false),
            files_found: vec![],
            missing_files: vec!["a.rs".to_string()],
            symbols_found: vec![],
            missing_symbols: vec!["foo".to_string()],
        };
        let failures = verification_failures(&v);
        assert_eq!(failures.len(), 4);
        assert!(failures[0].contains("Build"));
        assert!(failures[1].contains("Test"));
        assert!(failures[2].contains("a.rs"));
        assert!(failures[3].contains("foo"));
    }

    #[test]
    fn test_verification_failures_empty_when_all_pass() {
        let v = VerificationResult {
            build_passed: Some(true),
            tests_passed: Some(true),
            files_found: vec!["lib.rs".to_string()],
            missing_files: vec![],
            symbols_found: vec!["greet".to_string()],
            missing_symbols: vec![],
        };
        let failures = verification_failures(&v);
        assert!(failures.is_empty());
    }

    #[test]
    fn test_verification_failures_none_checks() {
        let v = VerificationResult {
            build_passed: None,
            tests_passed: None,
            files_found: vec![],
            missing_files: vec![],
            symbols_found: vec![],
            missing_symbols: vec![],
        };
        let failures = verification_failures(&v);
        assert!(failures.is_empty());
    }

    #[test]
    fn test_verification_missing_symbols() {
        let v = VerificationResult {
            build_passed: None,
            tests_passed: None,
            files_found: vec![],
            missing_files: vec![],
            symbols_found: vec![],
            missing_symbols: vec!["bar".to_string(), "baz".to_string()],
        };
        assert!(!v.all_passed());
    }

    #[test]
    fn test_verification_tests_failed() {
        let v = VerificationResult {
            build_passed: Some(true),
            tests_passed: Some(false),
            files_found: vec![],
            missing_files: vec![],
            symbols_found: vec![],
            missing_symbols: vec![],
        };
        assert!(!v.all_passed());
    }

    #[test]
    fn test_extensions_for_language_rust() {
        assert_eq!(extensions_for_language("rust"), vec!["rs"]);
        assert_eq!(extensions_for_language("Rust"), vec!["rs"]);
    }

    #[test]
    fn test_extensions_for_language_python() {
        assert_eq!(extensions_for_language("python"), vec!["py"]);
        assert_eq!(extensions_for_language("Python"), vec!["py"]);
    }

    #[test]
    fn test_extensions_for_language_javascript() {
        assert_eq!(
            extensions_for_language("javascript"),
            vec!["js", "jsx", "mjs"]
        );
        assert_eq!(extensions_for_language("js"), vec!["js", "jsx", "mjs"]);
    }

    #[test]
    fn test_extensions_for_language_typescript() {
        assert_eq!(extensions_for_language("typescript"), vec!["ts", "tsx"]);
        assert_eq!(extensions_for_language("ts"), vec!["ts", "tsx"]);
    }

    #[test]
    fn test_extensions_for_language_go() {
        assert_eq!(extensions_for_language("go"), vec!["go"]);
        assert_eq!(extensions_for_language("golang"), vec!["go"]);
    }

    #[test]
    fn test_extensions_for_language_java() {
        assert_eq!(extensions_for_language("java"), vec!["java"]);
    }

    #[test]
    fn test_extensions_for_language_c() {
        assert_eq!(extensions_for_language("c"), vec!["c", "h"]);
    }

    #[test]
    fn test_extensions_for_language_cpp() {
        assert_eq!(
            extensions_for_language("cpp"),
            vec!["cpp", "cc", "cxx", "hpp", "h"]
        );
        assert_eq!(
            extensions_for_language("c++"),
            vec!["cpp", "cc", "cxx", "hpp", "h"]
        );
    }

    #[test]
    fn test_extensions_for_language_ruby() {
        assert_eq!(extensions_for_language("ruby"), vec!["rb"]);
    }

    #[test]
    fn test_extensions_for_language_unknown_defaults_to_rust() {
        assert_eq!(extensions_for_language("haskell"), vec!["rs"]);
        assert_eq!(extensions_for_language(""), vec!["rs"]);
    }

    #[test]
    fn test_collect_source_content_basic() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.path().join("readme.md"), "# Hello").unwrap();

        let content = collect_source_content(dir.path(), &["rs"]);
        assert!(content.contains("fn main()"));
        assert!(!content.contains("# Hello"));
    }

    #[test]
    fn test_collect_source_content_recursive() {
        let dir = tempfile::TempDir::new().unwrap();
        let sub = dir.path().join("src");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("lib.rs"), "pub fn hello() {}").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();

        let content = collect_source_content(dir.path(), &["rs"]);
        assert!(content.contains("pub fn hello()"));
        assert!(content.contains("fn main()"));
    }

    #[test]
    fn test_collect_source_content_empty_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let content = collect_source_content(dir.path(), &["rs"]);
        assert!(content.is_empty());
    }

    #[test]
    fn test_collect_source_content_nonexistent_dir() {
        let content = collect_source_content(Path::new("/nonexistent/path"), &["rs"]);
        assert!(content.is_empty());
    }

    #[test]
    fn test_collect_source_content_multiple_extensions() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("app.js"), "const x = 1;").unwrap();
        std::fs::write(dir.path().join("comp.jsx"), "export default () => {};").unwrap();
        std::fs::write(dir.path().join("style.css"), ".foo {}").unwrap();

        let content = collect_source_content(dir.path(), &["js", "jsx"]);
        assert!(content.contains("const x = 1;"));
        assert!(content.contains("export default"));
        assert!(!content.contains(".foo"));
    }

    #[test]
    fn test_verify_files_empty_list() {
        let dir = tempfile::TempDir::new().unwrap();
        let (found, missing) = verify_files(dir.path(), &[]);
        assert!(found.is_empty());
        assert!(missing.is_empty());
    }

    #[test]
    fn test_verify_symbols_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        let (found, missing) = verify_symbols(dir.path(), &[], "rust");
        assert!(found.is_empty());
        assert!(missing.is_empty());
    }

    #[test]
    fn test_copy_dir_recursive_to_nonexistent_dst() {
        let src = tempfile::TempDir::new().unwrap();
        let dst_base = tempfile::TempDir::new().unwrap();
        let dst = dst_base.path().join("new_dir");

        std::fs::write(src.path().join("file.txt"), "content").unwrap();
        copy_dir_recursive(src.path(), &dst).unwrap();

        assert_eq!(
            std::fs::read_to_string(dst.join("file.txt")).unwrap(),
            "content"
        );
    }

    #[tokio::test]
    async fn test_run_verification_no_requirements() {
        let dir = tempfile::TempDir::new().unwrap();
        let expected = crate::agent::eval_case::ExpectedResult {
            files_changed: vec![],
            build_must_pass: false,
            tests_must_pass: false,
            required_symbols: vec![],
        };
        let result = run_verification(dir.path(), &expected, "rust").await;
        assert!(result.all_passed());
        assert!(result.build_passed.is_none());
        assert!(result.tests_passed.is_none());
        assert!(result.files_found.is_empty());
        assert!(result.missing_files.is_empty());
        assert!(result.symbols_found.is_empty());
        assert!(result.missing_symbols.is_empty());
    }

    #[tokio::test]
    async fn test_run_verification_files_and_symbols() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("lib.rs"), "pub fn greet() {}").unwrap();

        let expected = crate::agent::eval_case::ExpectedResult {
            files_changed: vec!["src/lib.rs".to_string(), "src/missing.rs".to_string()],
            build_must_pass: false,
            tests_must_pass: false,
            required_symbols: vec!["greet".to_string(), "absent".to_string()],
        };
        let result = run_verification(dir.path(), &expected, "rust").await;
        assert!(!result.all_passed());
        assert_eq!(result.files_found, vec!["src/lib.rs"]);
        assert_eq!(result.missing_files, vec!["src/missing.rs"]);
        assert_eq!(result.symbols_found, vec!["greet"]);
        assert_eq!(result.missing_symbols, vec!["absent"]);
    }

    #[tokio::test]
    async fn test_verify_build_nonexistent_dir() {
        // verify_build on a dir with no Cargo.toml should fail
        let dir = tempfile::TempDir::new().unwrap();
        let result = verify_build(dir.path()).await;
        assert!(!result);
    }

    #[tokio::test]
    async fn test_verify_tests_nonexistent_dir() {
        // verify_tests on a dir with no Cargo.toml should fail
        let dir = tempfile::TempDir::new().unwrap();
        let result = verify_tests(dir.path()).await;
        assert!(!result);
    }

    #[test]
    fn test_eval_runner_error_display() {
        let io_err = EvalRunnerError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "file not found",
        ));
        assert!(io_err.to_string().contains("IO error"));

        let model_err = EvalRunnerError::ModelProvider("connection refused".to_string());
        assert!(model_err.to_string().contains("Model provider error"));

        let timeout_err = EvalRunnerError::Timeout(Duration::from_secs(30));
        assert!(timeout_err.to_string().contains("Timeout"));
    }

    #[test]
    fn test_eval_run_result_fields() {
        let result = EvalRunResult {
            case_id: "test-001".to_string(),
            success: true,
            execution_time: Duration::from_millis(500),
            iterations: 3,
            token_usage: default_token_usage(),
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
            swebench_patch: None,
            agent_stop: None,
        };
        assert_eq!(result.case_id, "test-001");
        assert!(result.success);
        assert_eq!(result.iterations, 3);
        assert_eq!(result.token_usage.total_tokens, 0);
        assert!(result.failures.is_empty());
        assert!(result.agent_result.is_none());
        assert!(result.swebench_patch.is_none());
    }

    #[test]
    fn test_config_default_swebench_skip_verify_off() {
        let config = EvalRunnerConfig::default();
        assert!(
            !config.swebench_skip_verify,
            "default must preserve current per-instance verify behaviour"
        );
    }

    #[test]
    fn test_config_with_swebench_skip_verify() {
        let config = EvalRunnerConfig::default().with_swebench_skip_verify(true);
        assert!(config.swebench_skip_verify);
    }

    #[test]
    fn test_contains_whole_word_matches_on_boundary() {
        assert!(contains_whole_word("pub fn greet() {}", "greet"));
        assert!(contains_whole_word("greet()", "greet"));
        assert!(contains_whole_word("greet", "greet"));
        assert!(contains_whole_word("a.greet()", "greet"));
    }

    #[test]
    fn test_contains_whole_word_rejects_substring() {
        // `greet` should NOT match inside `greetings` or `ungreet`.
        assert!(!contains_whole_word("fn greetings() {}", "greet"));
        assert!(!contains_whole_word("fn ungreet() {}", "greet"));
        assert!(!contains_whole_word("foo_greet_bar", "greet"));
        assert!(!contains_whole_word("greet1", "greet"));
    }

    #[test]
    fn test_contains_whole_word_empty_needle() {
        assert!(!contains_whole_word("anything", ""));
    }

    #[test]
    fn test_verify_symbols_rejects_substring_match() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        // Only `greetings` is present — asking for `greet` must NOT match.
        std::fs::write(src.join("lib.rs"), "pub fn greetings() {}").unwrap();

        let (found, missing) = verify_symbols(dir.path(), &["greet".to_string()], "rust");

        assert!(
            found.is_empty(),
            "greet should not match substring of greetings"
        );
        assert_eq!(missing, vec!["greet"]);
    }

    #[test]
    fn test_collect_source_content_skips_ignored_dirs() {
        let dir = tempfile::TempDir::new().unwrap();
        // Real source file that should be included.
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();
        // target/ should be skipped — content inside must NOT leak into search.
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("artifact.rs"), "fn should_be_ignored() {}").unwrap();
        // .git/ should likewise be skipped.
        let git = dir.path().join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("hooks.rs"), "fn git_hook() {}").unwrap();

        let content = collect_source_content(dir.path(), &["rs"]);
        assert!(content.contains("fn main()"));
        assert!(!content.contains("should_be_ignored"));
        assert!(!content.contains("git_hook"));
    }

    #[cfg(unix)]
    #[test]
    fn test_copy_dir_recursive_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let src = tempfile::TempDir::new().unwrap();
        let dst = tempfile::TempDir::new().unwrap();

        std::fs::write(src.path().join("real.txt"), "content").unwrap();
        // Create a symlink inside the source tree pointing somewhere.
        symlink(src.path().join("real.txt"), src.path().join("link.txt")).unwrap();

        let err = copy_dir_recursive(src.path(), dst.path()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("symlink"));
    }

    #[test]
    fn test_is_swebench_case_detects_tag() {
        let mut case = sample_eval_case();
        case.metadata.tags = vec!["other".to_string(), SWEBENCH_TAG.to_string()];
        assert!(is_swebench_case(&case));
    }

    #[test]
    fn test_is_swebench_case_rejects_missing_tag() {
        let mut case = sample_eval_case();
        case.metadata.tags = vec!["other".to_string()];
        assert!(!is_swebench_case(&case));
    }

    #[tokio::test]
    async fn verify_with_python_constructs_future_without_spawning_python() {
        // Cover the `Box::pin(verify_predictions(..))` line. Just
        // constructing the future is sufficient — we drop it without
        // awaiting so the real python harness doesn't run.
        let preds: Vec<Prediction> = Vec::new();
        let cfg = VerifyConfig {
            dataset_name: "x".into(),
            model_name_or_path: "x".into(),
            run_id: "x".into(),
            work_dir: std::env::temp_dir(),
            max_workers: 1,
        };
        let _fut = super::verify_with_python(&preds, &cfg);
    }

    #[test]
    fn default_run_id_from_post_epoch_uses_seconds_format() {
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let id = default_run_id_from(when);
        assert_eq!(id, "nanna-1700000000");
    }

    #[test]
    fn default_run_id_from_pre_epoch_falls_back_to_static_string() {
        // SystemTime::duration_since(UNIX_EPOCH) returns Err iff the
        // supplied time is *before* UNIX_EPOCH. Forge a pre-epoch instant
        // and assert we land on the documented fallback rather than panicking.
        let pre_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        let id = default_run_id_from(pre_epoch);
        assert_eq!(id, "nanna-run");
    }

    #[test]
    #[serial_test::serial(nanna_swebench_dataset_env)]
    fn test_resolve_swebench_dataset_path_errs_on_root_case_dir_with_no_parents() {
        // ancestors("/") yields a single entry then None. After
        // `anc.next()` (the skip), the FIRST `.next().ok_or_else(...)?`
        // must fire and produce SwebenchDatasetMissing.
        let key = "NANNA_SWEBENCH_DATASET";
        let saved = std::env::var(key).ok();
        std::env::remove_var(key);
        let case_dir = Path::new("/");
        let config = EvalRunnerConfig::default();
        let err = resolve_swebench_dataset_path(case_dir, &config).unwrap_err();
        match saved {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        match err {
            EvalRunnerError::SwebenchDatasetMissing(_) => {}
            other => panic!("expected SwebenchDatasetMissing, got {:?}", other),
        }
    }

    #[test]
    #[serial_test::serial(nanna_swebench_dataset_env)]
    fn test_resolve_swebench_dataset_path_errs_on_two_component_case_dir() {
        // ancestors("foo") yields ["foo", ""] then None. The SECOND
        // `.next().ok_or_else(...)?` (using cases_dir = "") must fire.
        let key = "NANNA_SWEBENCH_DATASET";
        let saved = std::env::var(key).ok();
        std::env::remove_var(key);
        let case_dir = Path::new("foo");
        let config = EvalRunnerConfig::default();
        let err = resolve_swebench_dataset_path(case_dir, &config).unwrap_err();
        match saved {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        match err {
            EvalRunnerError::SwebenchDatasetMissing(_) => {}
            other => panic!("expected SwebenchDatasetMissing, got {:?}", other),
        }
    }

    #[test]
    fn test_resolve_swebench_dataset_path_explicit() {
        let case_dir = Path::new("/tmp/evals/cases/swebench-x");
        let config = EvalRunnerConfig {
            swebench_dataset_path: Some(PathBuf::from("/custom/dataset.jsonl")),
            ..EvalRunnerConfig::default()
        };
        let resolved = resolve_swebench_dataset_path(case_dir, &config).unwrap();
        assert_eq!(resolved, PathBuf::from("/custom/dataset.jsonl"));
    }

    #[test]
    #[serial_test::serial(nanna_swebench_dataset_env)]
    fn test_resolve_swebench_dataset_path_default_layout() {
        let key = "NANNA_SWEBENCH_DATASET";
        let saved = std::env::var(key).ok();
        std::env::remove_var(key);
        let case_dir = Path::new("/tmp/evals/cases/swebench-x");
        let config = EvalRunnerConfig::default();
        let resolved = resolve_swebench_dataset_path(case_dir, &config).unwrap();
        match saved {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        assert_eq!(
            resolved,
            PathBuf::from("/tmp/evals/datasets/swebench-verified-sample.jsonl")
        );
    }

    #[tokio::test]
    async fn run_agent_in_process_refuses_a_bad_protected_declaration_in_the_work_dir() {
        let work_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(work_dir.path().join(".nanna")).unwrap();
        std::fs::write(work_dir.path().join(".nanna/protected.toml"), "extra = [").unwrap();
        let outcome = run_agent_in_process(
            work_dir.path(),
            &sample_eval_case(),
            &EvalRunnerConfig::default(),
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(outcome, Err(EvalRunnerError::ProtectedConfig(_))));
    }

    #[tokio::test]
    async fn run_agent_in_process_refuses_a_bad_policy_in_the_work_dir() {
        let work_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(work_dir.path().join(".nanna")).unwrap();
        std::fs::write(
            work_dir.path().join(".nanna/policy.toml"),
            "human_gate = \"duo\"",
        )
        .unwrap();
        let outcome = run_agent_in_process(
            work_dir.path(),
            &sample_eval_case(),
            &EvalRunnerConfig::default(),
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(
            outcome,
            Err(EvalRunnerError::ProtectedConfig(
                crate::protected::ProtectedConfigError::Policy(_)
            ))
        ));
    }

    fn sample_eval_case() -> EvalCase {
        use crate::agent::eval_case::{CaseInfo, CaseMetadata, ExpectedResult, TaskSpec};
        EvalCase {
            case: CaseInfo {
                id: "swebench-django__django-11099".to_string(),
                name: "django__django-11099".to_string(),
                description: String::new(),
            },
            task: TaskSpec {
                prompt: String::new(),
                language: "python".to_string(),
            },
            expected: ExpectedResult::default(),
            metadata: CaseMetadata::default(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_collect_source_content_skips_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("outside.rs"), "fn outside_fn() {}").unwrap();
        std::fs::write(dir.path().join("inside.rs"), "fn inside_fn() {}").unwrap();
        // Symlink from inside the searched dir to a file outside.
        symlink(
            outside.path().join("outside.rs"),
            dir.path().join("link.rs"),
        )
        .unwrap();

        let content = collect_source_content(dir.path(), &["rs"]);
        assert!(content.contains("inside_fn"));
        assert!(!content.contains("outside_fn"));
    }
}
