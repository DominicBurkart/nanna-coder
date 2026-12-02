use crate::tools::{Tool, ToolRegistry};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const MAX_ERROR_CHARS: usize = 600;
const BUILD_ERRORS: &[&str] = &[
    "could not compile",
    "failed to parse manifest",
    "failed to load manifest",
    "could not find `Cargo.toml`",
    "failed to run custom build command",
];
const INTERRUPTIONS: &[&str] = &["(signal: ", "No space left on device"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BuildCheck {
    Passed,
    Inconclusive { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuildOutcome {
    Passed,
    Failed(String),
    Inconclusive(String),
}

#[async_trait]
pub(crate) trait BuildChecker: Send + Sync {
    async fn check(&self) -> BuildOutcome;
}

pub(crate) struct SandboxedCheck<'a>(&'a dyn Tool);

impl<'a> SandboxedCheck<'a> {
    pub(crate) fn offered_by(registry: &'a ToolRegistry) -> Option<Self> {
        registry.get_tool("cargo_check").map(Self)
    }
}

#[async_trait]
impl BuildChecker for SandboxedCheck<'_> {
    async fn check(&self) -> BuildOutcome {
        match self.0.execute(json!({})).await {
            Ok(result) => classify(&result),
            Err(e) => {
                BuildOutcome::Inconclusive(bounded(&format!("cargo check could not run: {e}")))
            }
        }
    }
}

pub(crate) fn select<'a>(
    injected: Option<&'a dyn BuildChecker>,
    registry: Option<&'a ToolRegistry>,
) -> Option<Box<dyn BuildChecker + 'a>> {
    match injected {
        Some(checker) => Some(Box::new(Borrowed(checker))),
        None => registry
            .and_then(SandboxedCheck::offered_by)
            .map(|check| Box::new(check) as Box<dyn BuildChecker + 'a>),
    }
}

struct Borrowed<'a>(&'a dyn BuildChecker);

#[async_trait]
impl BuildChecker for Borrowed<'_> {
    async fn check(&self) -> BuildOutcome {
        self.0.check().await
    }
}

fn bounded(text: &str) -> String {
    text.chars().take(MAX_ERROR_CHARS).collect()
}

fn is_build_error(line: &str) -> bool {
    line.starts_with("error[")
        || (line.starts_with("error") && BUILD_ERRORS.iter().any(|marker| line.contains(marker)))
}

fn from_first_error(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().collect();
    let first = lines
        .iter()
        .position(|line| line.starts_with("error"))
        .unwrap_or(0);
    bounded(&lines[first..].join("\n"))
}

pub(crate) fn classify(result: &Value) -> BuildOutcome {
    if result["timed_out"] == true {
        return BuildOutcome::Inconclusive("cargo check timed out".to_string());
    }
    if result["success"] == true {
        return BuildOutcome::Passed;
    }
    let stderr = result["stderr"].as_str().unwrap_or_default();
    let interrupted = INTERRUPTIONS.iter().any(|marker| stderr.contains(marker));
    if !interrupted && stderr.lines().any(is_build_error) {
        BuildOutcome::Failed(from_first_error(stderr))
    } else {
        BuildOutcome::Inconclusive(bounded(&format!(
            "cargo check did not finish judging the code: {}",
            from_first_error(stderr)
        )))
    }
}

pub(crate) fn regression_message(errors: &str) -> String {
    format!(
        "The sandboxed cargo check passed before this task and fails on its changes. get_task_changes returns the partial changes. First errors:\n{}",
        bounded(errors)
    )
}

fn inconclusive(when: &str, reason: &str) -> BuildCheck {
    BuildCheck::Inconclusive {
        reason: format!("{when}: {reason}"),
    }
}

pub(crate) async fn settle(
    baseline: BuildOutcome,
    has_changes: bool,
    after: Option<Box<dyn BuildChecker + '_>>,
) -> Result<Option<BuildCheck>, String> {
    match baseline {
        BuildOutcome::Inconclusive(reason) => Ok(Some(inconclusive("before the task", &reason))),
        BuildOutcome::Failed(errors) => Ok(Some(inconclusive(
            "before the task",
            &format!("cargo check already failed: {errors}"),
        ))),
        BuildOutcome::Passed => {
            let Some(after) = after.filter(|_| has_changes) else {
                return Ok(None);
            };
            match after.check().await {
                BuildOutcome::Passed => Ok(Some(BuildCheck::Passed)),
                BuildOutcome::Inconclusive(reason) => {
                    Ok(Some(inconclusive("after the task", &reason)))
                }
                BuildOutcome::Failed(errors) => Err(errors),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effects::EffectClass;
    use crate::identity::AgentIdentity;
    use crate::task::identity_tests::tool_call_response;
    use crate::task::scheduler_tests::{git_repo, wait_for};
    use crate::task::tests::{stop_response, wrap_with_state_machine_responses, MockProvider};
    use crate::task::{TaskId, TaskManager, TaskStatus, DEFAULT_MAX_CONCURRENT_TASKS};
    use model::provider::ModelProvider;
    use model::types::ChatResponse;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    const COMPILE_ERROR: &str = "    Checking x v0.1.0 (/w)\nerror[E0425]: cannot find value `missing` in this scope\n --> src/lib.rs:1:15\n\nFor more information about this error, try `rustc --explain E0425`.\nerror: could not compile `x` (lib) due to 1 previous error\n";

    type Log = Arc<Mutex<Vec<&'static str>>>;

    struct Scripted {
        outcomes: Mutex<VecDeque<BuildOutcome>>,
        log: Log,
    }

    impl Scripted {
        fn new(outcomes: &[BuildOutcome]) -> Arc<Self> {
            Arc::new(Self {
                outcomes: Mutex::new(outcomes.iter().cloned().collect()),
                log: Log::default(),
            })
        }

        fn calls(&self) -> usize {
            let log = self.log.lock().unwrap();
            log.iter().filter(|entry| **entry == "check").count()
        }
    }

    #[async_trait]
    impl BuildChecker for Scripted {
        async fn check(&self) -> BuildOutcome {
            self.log.lock().unwrap().push("check");
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .expect("an unexpected extra build check")
        }
    }

    fn passed() -> BuildOutcome {
        BuildOutcome::Passed
    }

    fn broken(text: &str) -> BuildOutcome {
        BuildOutcome::Failed(text.to_string())
    }

    fn unsure(text: &str) -> BuildOutcome {
        BuildOutcome::Inconclusive(text.to_string())
    }

    fn git(repo: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    fn plain_repo() -> tempfile::TempDir {
        let repo = git_repo();
        let origin = "git@github.com:example/repo.git";
        git(repo.path(), &["remote", "add", "origin", origin]);
        repo
    }

    fn cargo_repo() -> tempfile::TempDir {
        let repo = plain_repo();
        std::fs::write(repo.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "add manifest"]);
        repo
    }

    fn writer() -> AgentIdentity {
        let mut identity = crate::identity::example();
        identity.scope.max_effect = EffectClass::Workspace;
        identity.scope.paths = vec!["**".to_string()];
        identity.scope.tools = vec!["write_file".parse().unwrap(), "read_file".parse().unwrap()];
        identity
    }

    fn writes_a_file() -> Vec<ChatResponse> {
        wrap_with_state_machine_responses(vec![
            tool_call_response(
                "write_file",
                json!({ "path": "src/new.rs", "content": "fn broken() {}" }),
            ),
            stop_response("done"),
        ])
    }

    fn changes_nothing() -> Vec<ChatResponse> {
        wrap_with_state_machine_responses(vec![stop_response("done")])
    }

    fn reader() -> AgentIdentity {
        let mut identity = writer();
        identity.scope.tools = vec!["read_file".parse().unwrap()];
        identity
    }

    async fn run(
        repo: &std::path::Path,
        checker: &Arc<Scripted>,
        responses: Vec<ChatResponse>,
        identity: AgentIdentity,
    ) -> (TaskManager, TaskId, TaskStatus) {
        let log = Arc::clone(&checker.log);
        let provider: Arc<dyn ModelProvider> = MockProvider::with_hook(
            responses,
            Box::new(move || log.lock().unwrap().push("model")),
        );
        let manager = TaskManager::new(DEFAULT_MAX_CONCURRENT_TASKS)
            .with_build_checker(Arc::clone(checker) as Arc<dyn BuildChecker>);
        let id = manager
            .submit_with_identity(
                "Test".to_string(),
                repo.to_path_buf(),
                "HEAD".to_string(),
                "mock".to_string(),
                20,
                provider,
                Some(identity),
            )
            .await;
        let task = wait_for(&manager, &id, TaskStatus::is_terminal).await;
        (manager, id, task.status)
    }

    fn completed_check(status: &TaskStatus) -> Option<BuildCheck> {
        match status {
            TaskStatus::Completed { result, .. } => result.build_check.clone(),
            other => panic!("expected a completed task, got {other:?}"),
        }
    }

    fn reason_of(check: Option<BuildCheck>) -> String {
        match check {
            Some(BuildCheck::Inconclusive { reason }) => reason,
            other => panic!("expected an inconclusive check, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_build_that_passed_before_and_fails_after_fails_the_task() {
        let repo = cargo_repo();
        let errors = "error[E0425]: cannot find value `missing` in this scope";
        let checker = Scripted::new(&[passed(), broken(errors)]);
        let (manager, id, status) = run(repo.path(), &checker, writes_a_file(), writer()).await;
        let TaskStatus::Failed {
            error, diagnostics, ..
        } = &status
        else {
            panic!("expected a failed task, got {status:?}");
        };
        assert_eq!(diagnostics.error_type, "BuildRegressed");
        assert_eq!(diagnostics.failure_kind().as_str(), "build_regressed");
        assert!(error.contains(errors), "{error}");
        assert!(error.contains("get_task_changes"), "{error}");
        assert!(diagnostics
            .partial_changes
            .as_deref()
            .is_some_and(|patch| patch.contains("src/new.rs")));
        assert_eq!(diagnostics.tool_call_history[0].tool_name, "write_file");
        assert!(diagnostics.iterations_completed > 0);
        assert_eq!(checker.calls(), 2);

        let task = manager.poll(&id).await.unwrap();
        let gate = crate::auditor::test_support::fixture_gate();
        let view = crate::mcp::results::status_view(&gate, &task);
        assert_eq!(view["reason_code"], "build_regressed");
        assert_eq!(view["retryable"], true);
        assert!(view["fix"].as_str().unwrap().contains("get_task_changes"));
        let message = view["message"].as_str().unwrap();
        assert!(!message.contains(errors), "{message}");
        assert!(message.contains("withheld"), "{message}");

        let held =
            crate::mcp::results::handle_get_task_changes(&manager, &json!({ "task_id": id.0 }))
                .await
                .unwrap();
        assert_eq!(held["isError"], true);
        let text = held["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("quarantined"), "{text}");
        assert!(!text.contains("fn broken() {}"), "{text}");

        let artifact = manager.artifact_lookup(&id).await.unwrap().1.remove(0);
        let verdict =
            crate::artifacts::tests::verdict_for(&artifact, crate::artifacts::Decision::Released);
        manager
            .apply_artifact_verdict(&id, "patch", verdict)
            .await
            .unwrap();
        let task = manager.poll(&id).await.unwrap();
        let view = crate::mcp::results::status_view(&gate, &task);
        assert!(view["message"].as_str().unwrap().contains(errors));
        let changes =
            crate::mcp::results::handle_get_task_changes(&manager, &json!({ "task_id": id.0 }))
                .await
                .unwrap();
        let text = changes["content"][1]["text"].as_str().unwrap();
        assert!(text.contains("src/new.rs"), "{text}");
        assert!(text.contains("fn broken() {}"), "{text}");
    }

    #[tokio::test]
    async fn the_baseline_runs_before_the_model_and_the_second_check_after_it() {
        let repo = cargo_repo();
        let checker = Scripted::new(&[passed(), passed()]);
        run(repo.path(), &checker, writes_a_file(), writer()).await;
        let log = checker.log.lock().unwrap();
        assert_eq!(log.first(), Some(&"check"), "{log:?}");
        assert_eq!(log.last(), Some(&"check"), "{log:?}");
        assert!(log.contains(&"model"), "{log:?}");
        assert_eq!(log.iter().filter(|e| **e == "check").count(), 2);
    }

    #[tokio::test]
    async fn a_build_that_passes_both_times_completes_and_says_so() {
        let repo = cargo_repo();
        let checker = Scripted::new(&[passed(), passed()]);
        let (_, _, status) = run(repo.path(), &checker, writes_a_file(), writer()).await;
        assert_eq!(completed_check(&status), Some(BuildCheck::Passed));
        assert_eq!(checker.calls(), 2);
    }

    #[tokio::test]
    async fn a_baseline_that_fails_or_cannot_run_never_fails_the_task() {
        for (baseline, needle) in [
            (broken("error[E0001]: already broken"), "already broken"),
            (unsure("sandbox refused to start"), "sandbox refused"),
        ] {
            let repo = cargo_repo();
            let checker = Scripted::new(std::slice::from_ref(&baseline));
            let (_, _, status) = run(repo.path(), &checker, writes_a_file(), writer()).await;
            let reason = reason_of(completed_check(&status));
            assert!(reason.contains("before the task"), "{reason}");
            assert!(reason.contains(needle), "{reason}");
            assert_eq!(checker.calls(), 1);
        }
    }

    #[tokio::test]
    async fn a_second_check_that_cannot_run_never_fails_the_task() {
        let repo = cargo_repo();
        let checker = Scripted::new(&[passed(), unsure("cargo check timed out")]);
        let (_, _, status) = run(repo.path(), &checker, writes_a_file(), writer()).await;
        let reason = reason_of(completed_check(&status));
        assert!(reason.contains("after the task"), "{reason}");
        assert!(reason.contains("timed out"), "{reason}");
    }

    #[tokio::test]
    async fn a_run_that_changes_nothing_is_not_checked_again() {
        let repo = cargo_repo();
        let checker = Scripted::new(&[passed()]);
        let (_, _, status) = run(repo.path(), &checker, changes_nothing(), reader()).await;
        assert_eq!(completed_check(&status), None);
        assert_eq!(checker.calls(), 1);

        let checker = Scripted::new(&[unsure("no helper")]);
        let (_, _, status) = run(repo.path(), &checker, changes_nothing(), reader()).await;
        assert!(reason_of(completed_check(&status)).contains("no helper"));
    }

    #[tokio::test]
    async fn a_run_that_fails_on_its_own_keeps_its_failure_and_is_not_checked_again() {
        let repo = cargo_repo();
        let checker = Scripted::new(&[passed()]);
        let (_, _, status) = run(repo.path(), &checker, vec![], writer()).await;
        let TaskStatus::Failed { diagnostics, .. } = &status else {
            panic!("expected a failed task, got {status:?}");
        };
        assert_ne!(diagnostics.error_type, "BuildRegressed");
        assert_eq!(checker.calls(), 1);
    }

    #[tokio::test]
    async fn a_workspace_without_a_manifest_is_never_checked() {
        let repo = plain_repo();
        let checker = Scripted::new(&[]);
        let (_, _, status) = run(repo.path(), &checker, writes_a_file(), writer()).await;
        assert_eq!(completed_check(&status), None);
        assert_eq!(checker.calls(), 0);
    }

    #[tokio::test]
    async fn a_task_whose_card_is_not_granted_cargo_check_is_not_checked() {
        let repo = cargo_repo();
        let provider: Arc<dyn ModelProvider> = MockProvider::new(writes_a_file());
        let manager = TaskManager::new(DEFAULT_MAX_CONCURRENT_TASKS);
        let id = manager
            .submit_with_identity(
                "Test".to_string(),
                repo.path().to_path_buf(),
                "HEAD".to_string(),
                "mock".to_string(),
                20,
                provider,
                Some(writer()),
            )
            .await;
        let task = wait_for(&manager, &id, TaskStatus::is_terminal).await;
        assert_eq!(completed_check(&task.status), None);
    }

    #[tokio::test]
    async fn only_a_registry_offering_the_sandboxed_tool_yields_a_checker() {
        use crate::exec_capabilities::tests::{fixture, identity_with, ready_environment};
        let f = fixture();
        let env = ready_environment(f.bin.path(), f.home.path());
        assert!(SandboxedCheck::offered_by(&ToolRegistry::new()).is_none());

        let mut registry = ToolRegistry::new();
        registry.register_exec_capabilities(f.repo.path(), &identity_with("\"cargo_test\""), &env);
        assert!(SandboxedCheck::offered_by(&registry).is_none());

        let mut registry = ToolRegistry::new();
        registry.register_exec_capabilities(f.repo.path(), &identity_with("\"cargo_check\""), &env);
        let checker = SandboxedCheck::offered_by(&registry).expect("cargo_check is offered");
        match checker.check().await {
            BuildOutcome::Inconclusive(reason) => {
                assert!(reason.contains("could not run"), "{reason}");
            }
            other => panic!("a missing sandbox helper must be inconclusive, got {other:?}"),
        }
        assert!(!f.repo.path().join("Cargo.lock").exists());
    }

    fn cargo_result(success: bool, timed_out: bool, stderr: &str) -> Value {
        json!({ "success": success, "timed_out": timed_out, "stderr": stderr, "stdout": "" })
    }

    #[test]
    fn a_successful_check_passes() {
        assert_eq!(classify(&cargo_result(true, false, "")), passed());
    }

    #[test]
    fn compiler_manifest_and_build_script_errors_are_failures() {
        for stderr in [
            COMPILE_ERROR,
            "error[E0599]: truncated output with no summary line",
            "error: expected item, found `}`\nerror: could not compile `x` (lib) due to 1 previous error",
            "error: failed to parse manifest at `/w/Cargo.toml`",
            "error: failed to load manifest for workspace member `/w/a`",
            "error: could not find `Cargo.toml` in `/w` or any parent directory",
            "error: failed to run custom build command for `x v0.1.0`",
        ] {
            assert!(
                matches!(classify(&cargo_result(false, false, stderr)), BuildOutcome::Failed(_)),
                "{stderr}"
            );
        }
    }

    #[test]
    fn a_check_that_could_not_judge_the_code_is_inconclusive() {
        for stderr in [
            "",
            "sandbox refused to start: unshare: Operation not permitted",
            "cannot execute cargo: No such file or directory",
            "error: the lock file /w/Cargo.lock needs to be updated but --frozen was passed to prevent this",
            "error: no matching package named `serde_new` found",
            "error: could not compile `x` (lib)\n\nCaused by:\n  process didn't exit successfully: `rustc` (signal: 9, SIGKILL: kill)",
            "error[E0000]: x\nerror: could not compile `x`: No space left on device (os error 28)",
            "warning: could not compile is only mentioned here",
        ] {
            assert!(
                matches!(
                    classify(&cargo_result(false, false, stderr)),
                    BuildOutcome::Inconclusive(_)
                ),
                "{stderr}"
            );
        }
        let timed_out = classify(&cargo_result(false, true, COMPILE_ERROR));
        assert!(
            matches!(&timed_out, BuildOutcome::Inconclusive(reason) if reason.contains("timed out")),
            "{timed_out:?}"
        );
        assert!(matches!(
            classify(&json!({})),
            BuildOutcome::Inconclusive(_)
        ));
    }

    #[test]
    fn the_reported_errors_start_at_the_first_error_and_are_bounded() {
        let BuildOutcome::Failed(errors) = classify(&cargo_result(false, false, COMPILE_ERROR))
        else {
            panic!("expected a failure");
        };
        assert!(errors.starts_with("error[E0425]"), "{errors}");
        let long = format!("error[E0425]: first\n{}", "\u{00e9}".repeat(50_000));
        let BuildOutcome::Failed(errors) = classify(&cargo_result(false, false, &long)) else {
            panic!("expected a failure");
        };
        assert!(errors.starts_with("error[E0425]: first"), "{errors}");
        assert!(errors.chars().count() <= MAX_ERROR_CHARS);
        assert!(regression_message(&errors).chars().count() <= 1000);
    }
}
