//! `harness-score` — drive nanna across a SWE-bench dataset, persist
//! per-instance state across sittings, and emit a leaderboard-comparable
//! score line into `evals/scorecards/index.jsonl`.
//!
//! Most of the testable logic lives in [`harness::eval::scoring`]; this
//! binary is the async glue that calls `run_eval` (per instance) and
//! `verify_predictions` (once in `--finalize`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use clap::Parser;
use harness::eval::run_setup::{check_setup, fingerprint, Compared, RunSetup};
use harness::eval::runner::{
    capture_swebench_patch, probe_agent, run_eval, EvalRunResult, EvalRunnerConfig,
    EvalRunnerError, AGENT_DEFAULT_NUM_CTX,
};
use harness::eval::scoring::{
    accept_exhausted, account_for_dataset, aggregate_scorecard, append_line, attempts_exhausted,
    eval_case_for, fresh_before_retries, instance_state_from_outcome, load_all_states,
    outcome_from_run_eval, predictions_dir, read_state, resolve_model, sanitize_model_for_path,
    state_path, states_dir, verdict_without_evaluator, write_dataset_report, write_state,
    AgentMetrics, AttemptBudget, AttemptOutcome, InstanceState, InstanceStatus, Scorecard,
    ScorecardCategory, ScorecardMetadata, StoredVerdict, TerminalReason,
};
#[cfg(unix)]
use harness::eval::supervisor::{supervise, SUPERVISE_ARG};
use harness::eval::swebench::{load_swebench_dataset, SWEBenchTask};
use harness::eval::swebench_verify::{verify_predictions, Prediction, VerifyConfig};
use harness::pod::{ensure_running, EnsureConfig};

fn parse_category(s: &str) -> Result<ScorecardCategory, String> {
    ScorecardCategory::from_str(s)
}

#[derive(Parser, Debug)]
#[command(
    name = "harness-score",
    about = "Run nanna across a SWE-bench dataset, persist state, emit a scorecard line"
)]
struct Args {
    #[arg(long)]
    dataset: PathBuf,

    #[arg(long)]
    state_dir: PathBuf,

    /// Eval-track discriminator. Required so the scorecard row written to
    /// `evals/scorecards/index.jsonl` is unambiguously attributable to one
    /// of the four categories (nanna_solo, claude_solo, claude_mcp_claude,
    /// claude_mcp_nanna_gemma4).
    #[arg(long, value_parser = parse_category)]
    category: ScorecardCategory,

    /// Foundational model that drives the agent loop / orchestrator.
    /// Takes precedence over the deprecated `--model` flag and over the
    /// `NANNA_EVAL_MODEL` / `MODEL` env vars.
    #[arg(long)]
    orchestrator_model: Option<String>,

    /// Worker-side model when running an MCP-delegated category. Recorded
    /// on the scorecard row but not yet wired through to a worker provider
    /// (that lands in the runner-mode PR).
    #[arg(long)]
    worker_model: Option<String>,

    /// Deprecated alias for `--orchestrator-model`. Retained so resumed
    /// runs from before schema v2 do not break.
    #[arg(long)]
    model: Option<String>,

    #[arg(long)]
    max_instances: Option<usize>,

    #[arg(long, default_value_t = 4)]
    max_workers: usize,

    #[arg(long, default_value_t = 86400)]
    timeout_secs: u64,

    #[arg(long, default_value_t = 100)]
    max_iterations: usize,

    #[arg(long, default_value = "SWE-bench/SWE-bench_Verified")]
    dataset_name: String,

    #[arg(long)]
    run_id: Option<String>,

    #[arg(long)]
    ollama_url: Option<String>,

    #[arg(long, default_value_t = 900)]
    pod_timeout_secs: u64,

    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    max_attempts: u32,

    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    max_consecutive_infra_failures: u32,

    #[arg(long)]
    finalize: bool,

    #[arg(long, requires = "finalize")]
    accept_exhausted: bool,
}

fn iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

fn run_id_default() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("nanna-{secs}")
}

fn git_capture(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() -> ExitCode {
    #[cfg(unix)]
    {
        let mut raw = std::env::args_os().skip(1);
        if raw.next().is_some_and(|first| first == SUPERVISE_ARG) {
            let Some(program) = raw.next() else {
                eprintln!("::error::{SUPERVISE_ARG} needs a program to run");
                return ExitCode::from(2);
            };
            supervise(program, raw.collect());
        }
    }
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) } != 0 {
        eprintln!(
            "::error::failed to hide this process from the agent: {}",
            std::io::Error::last_os_error()
        );
        return ExitCode::from(2);
    }
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(run()),
        Err(e) => {
            eprintln!("::error::failed to start the runtime: {e}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> ExitCode {
    let args = Args::parse();
    // `--orchestrator-model` is canonical; `--model` is the back-compat
    // alias, used only when the new flag is absent.
    let cli_model = args.orchestrator_model.as_deref().or(args.model.as_deref());
    let model = resolve_model(cli_model, "qwen3:0.6b");
    let run_id = args.run_id.clone().unwrap_or_else(run_id_default);

    if let Err(e) = std::fs::create_dir_all(predictions_dir(&args.state_dir)) {
        eprintln!("::error::failed to create predictions dir: {e}");
        return ExitCode::from(2);
    }
    if let Err(e) = std::fs::create_dir_all(states_dir(&args.state_dir)) {
        eprintln!("::error::failed to create state dir: {e}");
        return ExitCode::from(2);
    }

    let _lock = match lock_state_dir(&args.state_dir) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("::error::{e}");
            return ExitCode::from(2);
        }
    };

    if args.finalize {
        return finalize(&args, &model, &run_id).await;
    }
    score_loop(&args, &model, &run_id).await
}

async fn score_loop(args: &Args, model: &str, run_id: &str) -> ExitCode {
    let tasks = match load_swebench_dataset(&args.dataset) {
        Ok(t) => t,
        Err(e) => {
            eprintln!(
                "::error::failed to load dataset {}: {e}",
                args.dataset.display()
            );
            return ExitCode::from(2);
        }
    };
    if tasks.is_empty() {
        eprintln!("::error::dataset {} is empty", args.dataset.display());
        return ExitCode::from(2);
    }
    println!(
        "loaded {} instances from {} (model={model}, run-id={run_id})",
        tasks.len(),
        args.dataset.display()
    );

    let probe = match probe_agent().await {
        Ok(probe) => probe,
        Err(e) => {
            eprintln!("::error::cannot tell what the agent supports: {e}");
            return ExitCode::from(2);
        }
    };
    let contract = probe.as_ref().is_some_and(|p| p.report_contract);
    println!(
        "agent report contract (from `agent --help`): {}",
        if contract { "yes" } else { "no" }
    );
    let agent = probe.as_ref().map(|p| p.binary.as_path());
    if let Err(e) = run_setup(args, model, agent, contract)
        .and_then(|setup| check_setup(&args.state_dir, &setup, Compared::Everything))
    {
        eprintln!("::error::{e}");
        return ExitCode::from(2);
    }
    if let Err(code) = recover_interrupted(args, &tasks).await {
        return code;
    }

    let mut unreadable = 0usize;
    let mut candidates = Vec::with_capacity(tasks.len());
    for task in &tasks {
        let path = state_path(&args.state_dir, &task.instance_id);
        match read_state(&path) {
            Ok(prior) => candidates.push((task, prior)),
            Err(e) => {
                eprintln!(
                    "::error::{}: {e}; not attempting {} until the file is repaired or removed",
                    path.display(),
                    task.instance_id
                );
                unreadable += 1;
            }
        }
    }
    let used: HashMap<&str, u32> = candidates
        .iter()
        .filter_map(|(task, prior)| {
            Some((task.instance_id.as_str(), prior.as_ref()?.agent_attempts))
        })
        .collect();
    let infra: HashMap<&str, u32> = candidates
        .iter()
        .filter_map(|(task, prior)| {
            Some((task.instance_id.as_str(), prior.as_ref()?.infra_failures))
        })
        .collect();
    let queue = fresh_before_retries(candidates, args.max_attempts);

    let mut attempted = 0usize;
    let mut infra_failed = 0usize;
    let mut server_unavailable = false;
    let mut consecutive = 0u32;
    let mut tripped = false;
    for task in &queue {
        if let Some(cap) = args.max_instances {
            if attempted >= cap {
                println!(
                    "reached --max-instances {cap}; {} instance(s) still queued",
                    queue.len() - attempted
                );
                break;
            }
        }
        if let Err(e) = ensure_model_server(args).await {
            eprintln!(
                "::error::model server is not available, stopping before {}: {e}",
                task.instance_id
            );
            server_unavailable = true;
            break;
        }
        attempted += 1;
        let label = format!("[{}/{}] {}", attempted, queue.len(), task.instance_id);
        let started = std::time::Instant::now();
        let transcript = match contract.then(|| transcript_path(args, &task.instance_id)) {
            Some(Ok(path)) => Some(path),
            Some(Err(e)) => {
                eprintln!("::error::failed to prepare the transcript directory: {e}");
                return ExitCode::from(2);
            }
            None => None,
        };
        let outcome =
            outcome_from_run_eval(attempt_instance(args, model, run_id, task, transcript).await);
        let wall = started.elapsed().as_secs();
        let budget = AttemptBudget {
            used: used.get(task.instance_id.as_str()).copied().unwrap_or(0),
            max: args.max_attempts,
            infra: infra.get(task.instance_id.as_str()).copied().unwrap_or(0),
        };
        let state = match instance_state_from_outcome(
            &args.state_dir,
            &task.instance_id,
            outcome,
            wall,
            budget,
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "::error::failed to materialise state for {}: {e}",
                    task.instance_id
                );
                return ExitCode::from(2);
            }
        };
        let status = state.status;
        if let Err(e) = write_state(&args.state_dir, &state) {
            eprintln!(
                "::error::failed to write state for {}: {e}",
                task.instance_id
            );
            return ExitCode::from(2);
        }
        discard_workspace(&args.state_dir, &task.instance_id);
        println!(
            "{label} → {:?}/{:?} ({wall}s)",
            status, state.terminal_reason
        );
        if status == InstanceStatus::InfraFailure {
            infra_failed += 1;
            eprintln!(
                "::warning::{}: {}",
                task.instance_id,
                state.error.as_deref().unwrap_or("unknown failure")
            );
            if state.terminal_reason != TerminalReason::Interrupted {
                consecutive += 1;
            }
        } else {
            consecutive = 0;
        }
        if consecutive >= args.max_consecutive_infra_failures {
            eprintln!(
                "::error::{consecutive} consecutive infrastructure failures, stopping; \
                 fix the cause and run the same command again"
            );
            tripped = true;
            break;
        }
    }

    println!(
        "score-loop done: {attempted} instance(s) run in this invocation, \
         {infra_failed} infrastructure failure(s), {unreadable} unreadable state file(s)"
    );
    if unreadable > 0 || server_unavailable || tripped {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    }
}

fn lock_state_dir(state_dir: &std::path::Path) -> Result<std::fs::File, String> {
    let path = state_dir.join(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    fs4::FileExt::try_lock(&file).map_err(|e| {
        format!(
            "state directory {} is in use by another harness-score ({e})",
            state_dir.display()
        )
    })?;
    Ok(file)
}

fn run_setup(
    args: &Args,
    model: &str,
    agent: Option<&std::path::Path>,
    contract: bool,
) -> Result<RunSetup, String> {
    let hash = |path: &std::path::Path| {
        fingerprint(path).map_err(|e| format!("cannot hash {}: {e}", path.display()))
    };
    let harness = if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe().map_err(|e| e.to_string())?
    };
    Ok(RunSetup {
        agent: agent.map(hash).transpose()?,
        agent_report_contract: contract,
        harness: hash(&harness)?,
        dataset: hash(&args.dataset)?,
        dataset_name: args.dataset_name.clone(),
        model: model.to_string(),
        max_iterations: args.max_iterations,
        timeout_secs: args.timeout_secs,
        num_ctx: std::env::var("NANNA_NUM_CTX")
            .unwrap_or_else(|_| AGENT_DEFAULT_NUM_CTX.to_string()),
    })
}

fn workspace_path(state_dir: &std::path::Path, instance_id: &str) -> PathBuf {
    state_dir.join("work").join(instance_id)
}

fn discard_workspace(state_dir: &std::path::Path, instance_id: &str) {
    let path = workspace_path(state_dir, instance_id);
    if let Err(e) = std::fs::remove_dir_all(&path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("::warning::cannot remove {}: {e}", path.display());
        }
    }
}

async fn recover_interrupted(args: &Args, tasks: &[SWEBenchTask]) -> Result<(), ExitCode> {
    for task in tasks {
        let workspace = workspace_path(&args.state_dir, &task.instance_id);
        if !workspace.is_dir() {
            continue;
        }
        let Ok(prior) = read_state(&state_path(&args.state_dir, &task.instance_id)) else {
            continue;
        };
        let has_patch = prior.as_ref().is_some_and(|state| {
            matches!(
                state.status,
                InstanceStatus::CompletedDiff | InstanceStatus::Verified
            )
        });
        if !has_patch {
            let captured = match std::path::absolute(&workspace) {
                Ok(absolute) => capture_swebench_patch(&absolute, &task.base_commit).await,
                Err(e) => Err(EvalRunnerError::Io(e)),
            };
            let mut error = "interrupted: harness-score stopped during this attempt".to_string();
            let patch = match captured {
                Ok(patch) => patch,
                Err(e) => {
                    error = format!("{error}; its diff could not be captured: {e}");
                    String::new()
                }
            };
            let budget = AttemptBudget {
                used: prior.as_ref().map_or(0, |s| s.agent_attempts),
                max: args.max_attempts,
                infra: prior.as_ref().map_or(0, |s| s.infra_failures),
            };
            let outcome = AttemptOutcome::Interrupted {
                patch,
                metrics: AgentMetrics::default(),
                error,
            };
            let state =
                instance_state_from_outcome(&args.state_dir, &task.instance_id, outcome, 0, budget)
                    .map_err(|e| {
                        eprintln!("::error::failed to recover {}: {e}", task.instance_id);
                        ExitCode::from(2)
                    })?;
            save_state(args, &state)?;
            eprintln!(
                "::warning::{}: recovered an interrupted attempt",
                task.instance_id
            );
        }
        discard_workspace(&args.state_dir, &task.instance_id);
    }
    Ok(())
}

fn transcript_path(args: &Args, instance_id: &str) -> std::io::Result<PathBuf> {
    let directory = std::path::absolute(args.state_dir.join("transcripts"))?;
    std::fs::create_dir_all(&directory)?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok(directory.join(format!("{instance_id}.{nanos}.jsonl")))
}

async fn ensure_model_server(args: &Args) -> Result<(), String> {
    let mut config = EnsureConfig::from_env_and_flag(false);
    if let Some(url) = &args.ollama_url {
        config.probe_url = format!("{}/api/tags", url.trim_end_matches('/'));
    }
    let budget = Duration::from_secs(args.pod_timeout_secs);
    match tokio::time::timeout(budget, ensure_running(&config)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("bringing up the pod exceeded {budget:?}")),
    }
}

async fn attempt_instance(
    args: &Args,
    model: &str,
    run_id: &str,
    task: &SWEBenchTask,
    transcript: Option<PathBuf>,
) -> Result<EvalRunResult, EvalRunnerError> {
    let case = eval_case_for(task, Some(args.timeout_secs));
    let mut config = EvalRunnerConfig::default()
        .with_model(model)
        .with_max_iterations(args.max_iterations)
        .with_swebench_skip_verify(true);
    config.swebench_dataset_path = Some(args.dataset.clone());
    config.agent_transcript = transcript;
    config.swebench_workspace = Some(std::path::absolute(workspace_path(
        &args.state_dir,
        &task.instance_id,
    ))?);
    discard_workspace(&args.state_dir, &task.instance_id);
    #[cfg(unix)]
    {
        config.supervisor = Some(if cfg!(target_os = "linux") {
            PathBuf::from("/proc/self/exe")
        } else {
            std::env::current_exe()?
        });
    }
    config.swebench_hf_dataset = args.dataset_name.clone();
    config.swebench_run_id = run_id.to_string();
    config.model_base_url.clone_from(&args.ollama_url);

    let case_dir = args
        .dataset
        .parent()
        .map(|p| p.join("__synthetic"))
        .unwrap_or_else(|| std::path::PathBuf::from("__synthetic"));

    run_eval(&case, &case_dir, &config).await
}

async fn finalize(args: &Args, model: &str, run_id: &str) -> ExitCode {
    let tasks = match load_swebench_dataset(&args.dataset) {
        Ok(t) => t,
        Err(e) => {
            eprintln!(
                "::error::failed to load dataset {}: {e}",
                args.dataset.display()
            );
            return ExitCode::from(2);
        }
    };
    if let Err(e) = run_setup(args, model, None, false)
        .and_then(|setup| check_setup(&args.state_dir, &setup, Compared::WhatGradingDependsOn))
    {
        eprintln!("::error::{e}");
        return ExitCode::from(2);
    }
    if let Err(code) = recover_interrupted(args, &tasks).await {
        return code;
    }
    let mut loaded = match load_all_states(&args.state_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("::error::failed to read state dir: {e}");
            return ExitCode::from(2);
        }
    };
    if loaded.states.is_empty() && loaded.unreadable.is_empty() {
        eprintln!("::error::no state files under {}", args.state_dir.display());
        return ExitCode::from(2);
    }
    for (path, error) in &loaded.unreadable {
        eprintln!("::error::{}: {error}", path.display());
    }

    if args.accept_exhausted {
        for state in &mut loaded.states {
            if !attempts_exhausted(state, args.max_attempts) {
                continue;
            }
            *state = match accept_exhausted(&args.state_dir, state.clone()) {
                Ok(accepted) => accepted,
                Err(e) => {
                    eprintln!("::error::failed to accept {}: {e}", state.instance_id);
                    return ExitCode::from(2);
                }
            };
            if let Err(code) = save_state(args, state) {
                return code;
            }
        }
    }

    let model_name_or_path = format!(
        "{}__{}",
        args.category.as_str(),
        sanitize_model_for_path(model)
    );
    let accounts = account_for_dataset(
        &args.state_dir,
        tasks.iter().map(|t| t.instance_id.as_str()),
        &loaded,
    );
    if let Err(e) = write_dataset_report(&args.state_dir, &model_name_or_path, &accounts) {
        eprintln!("::error::failed to write the dataset report: {e}");
        return ExitCode::from(2);
    }
    let count = |reason| {
        accounts
            .iter()
            .filter(|a| a.terminal_reason == reason)
            .count()
    };
    let unreadable = count(TerminalReason::UnreadableState);
    println!(
        "finalize: dataset={} missing={} infra_failed={} (missing includes {unreadable} \
         unreadable)",
        accounts.len(),
        count(TerminalReason::NotAttempted) + unreadable,
        count(TerminalReason::InfraFailure) + count(TerminalReason::Interrupted),
    );

    let mut states: Vec<InstanceState> = Vec::with_capacity(accounts.len());
    let mut predictions: Vec<Prediction> = Vec::new();
    for account in accounts {
        let Some(mut state) = account.state else {
            continue;
        };
        if state.status == InstanceStatus::CompletedDiff {
            match verdict_without_evaluator(&account.model_patch) {
                Some(verdict) => {
                    state = state.with_verdict(verdict);
                    if let Err(code) = save_state(args, &state) {
                        return code;
                    }
                }
                None => predictions.push(Prediction {
                    instance_id: account.instance_id,
                    model_patch: account.model_patch,
                }),
            }
        }
        states.push(state);
    }
    println!("finalize: {} patch(es) awaiting verify", predictions.len());

    if !predictions.is_empty() {
        let verify_dir = args.state_dir.join("verify");
        if let Err(e) = std::fs::create_dir_all(&verify_dir) {
            eprintln!("::error::failed to create verify dir: {e}");
            return ExitCode::from(2);
        }
        let verify_config = VerifyConfig {
            dataset_name: args.dataset_name.clone(),
            model_name_or_path,
            run_id: run_id.to_string(),
            work_dir: verify_dir,
            max_workers: args.max_workers,
        };
        let verdicts = match verify_predictions(&predictions, &verify_config).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("::error::verify_predictions failed: {e}");
                return ExitCode::from(2);
            }
        };
        for state in &mut states {
            if state.status != InstanceStatus::CompletedDiff {
                continue;
            }
            match verdicts.iter().find(|v| v.instance_id == state.instance_id) {
                Some(verdict) => {
                    *state = state.clone().with_verdict(StoredVerdict::from(verdict));
                    if let Err(code) = save_state(args, state) {
                        return code;
                    }
                }
                None => eprintln!(
                    "::warning::no upstream report for {}; left unverified",
                    state.instance_id
                ),
            }
        }
    }

    let commit = git_capture(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let branch = git_capture(&["rev-parse", "--abbrev-ref", "HEAD"]);
    let date = iso_now();
    let state_dir_label = args.state_dir.display().to_string();
    let metadata = ScorecardMetadata {
        date: &date,
        commit: &commit,
        branch: branch.as_deref(),
        pr: None,
        category: args.category,
        orchestrator_model: model,
        worker_model: args.worker_model.as_deref(),
        dataset: &args.dataset_name,
        state_dir: &state_dir_label,
    };
    let card = aggregate_scorecard(&states, tasks.len(), metadata);
    let line = match serde_json::to_string(&card) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("::error::failed to serialize scorecard: {e}");
            return ExitCode::from(2);
        }
    };

    let index_path = std::path::Path::new("evals/scorecards/index.jsonl");
    if let Err(e) = append_line(index_path, &line) {
        eprintln!("::error::failed to append scorecard: {e}");
        return ExitCode::from(2);
    }

    print_summary(&card);
    ExitCode::SUCCESS
}

fn save_state(args: &Args, state: &InstanceState) -> Result<(), ExitCode> {
    write_state(&args.state_dir, state).map_err(|e| {
        eprintln!(
            "::error::failed to update state for {}: {e}",
            state.instance_id
        );
        ExitCode::from(2)
    })
}

fn print_summary(card: &Scorecard) {
    println!();
    println!("=== Scorecard ===");
    println!("category:           {}", card.category);
    println!("dataset:            {}", card.dataset);
    println!("orchestrator_model: {}", card.orchestrator_model);
    if let Some(w) = card.worker_model.as_deref() {
        println!("worker_model:       {w}");
    }
    println!(
        "instances:          attempted={}, resolved={}, total={}",
        card.instances_attempted, card.instances_resolved, card.instances_total
    );
    println!(
        "unaccounted:        missing={}, infra_failed={}, unverified={}",
        card.instances_missing, card.instances_infra_failed, card.instances_unverified
    );
    println!(
        "attempts:           retried={}, exhausted={}",
        card.instances_retried, card.instances_exhausted
    );
    println!("score_pct:          {:.2}", card.score_pct);
    println!(
        "is_complete:        {} (only true rows are leaderboard-comparable)",
        card.is_complete
    );
    println!("commit:             {}", card.commit);
    println!("appended to evals/scorecards/index.jsonl");
}
