//! Integration tests for the eval runner.
//!
//! These tests require an Ollama instance to run the agent end-to-end.
//! Run with: `cargo test --test eval_runner_tests -- --ignored`

use harness::agent::eval_case::EvalCase;
use harness::eval::runner::{run_eval, EvalRunnerConfig, EvalRunnerError};
use std::path::PathBuf;

/// Locate the evals/cases directory relative to the workspace root.
fn cases_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("evals/cases")
}

#[tokio::test]
#[ignore] // requires Ollama instance
async fn test_run_eval_returns_result() {
    let cases_dir = cases_dir();
    let task_toml = cases_dir.join("happy-path-001/task.toml");
    let case = EvalCase::from_toml_file(&task_toml).unwrap();
    let case_dir = task_toml.parent().unwrap();

    let config = EvalRunnerConfig::default().with_max_iterations(10);
    let result = match run_eval(&case, case_dir, &config).await {
        Ok(r) => r,
        Err(EvalRunnerError::ModelProvider(msg)) => {
            eprintln!("test_run_eval_returns_result: model provider unavailable ({msg}); skipping");
            return;
        }
        Err(e) => panic!("run_eval failed unexpectedly: {e:?}"),
    };

    assert_eq!(result.case_id, "happy-path-001");
    assert!(result.execution_time.as_nanos() > 0);
}

#[tokio::test]
#[ignore] // requires Ollama instance
async fn test_run_eval_timeout() {
    let toml_str = r#"
[case]
id = "timeout-test"
name = "Timeout test"
description = "Should time out quickly"

[task]
prompt = "Do something impossible"

[metadata]
timeout_secs = 1
"#;
    let case = EvalCase::from_toml_str(toml_str).unwrap();

    // Give the agent many iterations but only 1 second timeout. With a real
    // Ollama provider wired into run_eval, the agent is expected to spend
    // at least a second in LLM calls for an open-ended prompt, which should
    // trip the 1s timeout. We assert specifically on the timeout path so the
    // test fails loudly if the timeout plumbing regresses — the previous
    // `result.is_ok() || Err(Timeout)` assertion was trivially satisfied
    // while a silent-fallback no-op agent existed.
    let config = EvalRunnerConfig::default().with_max_iterations(10000);

    // Use a temp dir as case_dir (no repo/ subdirectory)
    let tmp = tempfile::TempDir::new().unwrap();
    let result = run_eval(&case, tmp.path(), &config).await;

    match result {
        Err(EvalRunnerError::Timeout(_)) => {}
        Err(EvalRunnerError::ModelProvider(msg)) => {
            // Ollama reachability is a prerequisite of this #[ignore] test;
            // if provider init fails (e.g. daemon gone mid-suite), surface it
            // rather than panic so the failure mode is distinct from a real
            // timeout-plumbing regression.
            eprintln!(
                "test_run_eval_timeout: model provider unavailable ({msg}); \
                 skipping timeout assertion"
            );
        }
        other => panic!("expected Err(Timeout) (or ModelProvider unavailable), got {other:?}"),
    }
}

#[tokio::test]
#[ignore] // requires Ollama instance
async fn test_run_eval_isolation() {
    let cases_dir = cases_dir();
    let task_toml = cases_dir.join("happy-path-001/task.toml");
    let case = EvalCase::from_toml_file(&task_toml).unwrap();
    let case_dir = task_toml.parent().unwrap();
    let config = EvalRunnerConfig::default().with_max_iterations(5);

    let result1 = match run_eval(&case, case_dir, &config).await {
        Ok(r) => r,
        Err(EvalRunnerError::ModelProvider(msg)) => {
            eprintln!("test_run_eval_isolation: model provider unavailable ({msg}); skipping");
            return;
        }
        Err(e) => panic!("run_eval failed unexpectedly: {e:?}"),
    };
    let result2 = run_eval(&case, case_dir, &config)
        .await
        .expect("provider was reachable on first call; expected reachable here too");

    assert_eq!(result1.case_id, result2.case_id);
    assert!(result1.execution_time.as_nanos() > 0);
    assert!(result2.execution_time.as_nanos() > 0);
}

#[tokio::test]
#[ignore] // requires Ollama instance
async fn test_discover_and_run_all_cases() {
    let cases_dir = cases_dir();
    let cases = EvalCase::discover(&cases_dir).unwrap();
    assert!(
        cases.len() >= 3,
        "Expected at least 3 eval cases, found {}",
        cases.len()
    );

    let config = EvalRunnerConfig::default().with_max_iterations(5);

    for (eval_case, case_path) in &cases {
        match run_eval(eval_case, case_path, &config).await {
            Ok(result) => assert_eq!(result.case_id, eval_case.case.id),
            Err(EvalRunnerError::ModelProvider(msg)) => {
                eprintln!(
                    "test_discover_and_run_all_cases: model provider unavailable ({msg}); skipping"
                );
                return;
            }
            Err(e) => panic!(
                "run_eval failed unexpectedly for {}: {e:?}",
                eval_case.case.id
            ),
        }
    }
}

#[test]
fn harness_score_does_not_cap_an_instance_below_a_day_by_default() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_harness-score"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("[default: 86400]"), "{help}");
}

#[test]
fn the_runner_defaults_to_the_verified_dataset_swebench_can_read() {
    assert_eq!(
        EvalRunnerConfig::default().swebench_hf_dataset,
        "SWE-bench/SWE-bench_Verified"
    );
}

#[test]
fn harness_score_defaults_to_swebench_verified() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_harness-score"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("[default: SWE-bench/SWE-bench_Verified]"),
        "{help}"
    );
}

#[cfg(unix)]
mod harness_score_driver {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    const REPORT: &str = r#"
out=""; work=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --output-json) out="$2"; shift 2 ;;
    --work-dir) work="$2"; shift 2 ;;
    *) shift ;;
  esac
done
"#;

    const FINISH: &str = r#"
cat > "$out" <<'JSON'
{"schema_version":1,"task_completed":true,"iterations":1,"final_state":"Completed","result_summary":"done","token_usage":null,"tool_calls":[]}
JSON
"#;

    fn scrubbed(program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(key);
            }
        }
        cmd
    }

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = scrubbed("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn executable(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct Run {
        root: tempfile::TempDir,
        repo: PathBuf,
        extra_path: Option<PathBuf>,
    }

    impl Run {
        fn new(ids: &[&str]) -> Self {
            let root = tempfile::tempdir().unwrap();
            let repo = root.path().join("repo");
            std::fs::create_dir(&repo).unwrap();
            git(&repo, &["init", "--quiet"]);
            std::fs::write(repo.join("a.py"), "a = 1\n").unwrap();
            git(&repo, &["add", "-A"]);
            git(&repo, &["commit", "--quiet", "--no-gpg-sign", "-m", "base"]);
            let oid = git(&repo, &["rev-parse", "HEAD"]);
            let dataset: String = ids
                .iter()
                .map(|id| {
                    format!(
                        "{{\"instance_id\":\"{id}\",\"repo\":\"o/r\",\"base_commit\":\"{oid}\",\"patch\":\"\",\"test_patch\":\"\",\"problem_statement\":\"p\",\"FAIL_TO_PASS\":[],\"PASS_TO_PASS\":[]}}\n"
                    )
                })
                .collect();
            std::fs::write(root.path().join("dataset.jsonl"), dataset).unwrap();
            Self {
                root,
                repo,
                extra_path: None,
            }
        }

        fn agent(&self, body: &str) {
            let calls = self.root.path().join("calls");
            executable(
                &self.root.path().join("nanna"),
                &format!(
                    "#!/usr/bin/env bash\n[[ $2 == --help ]] && exit 0\necho call >> '{}'\n{REPORT}\n{body}\n",
                    calls.display()
                ),
            );
        }

        fn calls(&self) -> usize {
            std::fs::read_to_string(self.root.path().join("calls")).map_or(0, |c| c.lines().count())
        }

        fn score(&self, extra: &[&str]) -> Output {
            self.score_in("run", extra)
        }

        fn score_in(&self, state_dir: &str, extra: &[&str]) -> Output {
            self.command(state_dir, extra).output().unwrap()
        }

        fn command(&self, state_dir: &str, extra: &[&str]) -> Command {
            let mut cmd = scrubbed(env!("CARGO_BIN_EXE_harness-score"));
            cmd.current_dir(self.root.path())
                .args(["--dataset", "dataset.jsonl", "--state-dir", state_dir])
                .args(["--category", "nanna_solo", "--model", "m"])
                .args(extra)
                .env("NANNA_HARNESS_BIN", self.root.path().join("nanna"))
                .env("NANNA_SWEBENCH_TEST_REPO_URL", &self.repo)
                .env("NANNA_NO_ENSURE_POD", "1");
            if let Some(dir) = &self.extra_path {
                let path = std::env::var("PATH").unwrap();
                cmd.env("PATH", format!("{}:{path}", dir.display()));
            }
            cmd
        }

        fn file(&self, relative: &str) -> String {
            std::fs::read_to_string(self.root.path().join(relative))
                .unwrap_or_else(|e| panic!("{relative}: {e}"))
        }

        fn state(&self, id: &str) -> serde_json::Value {
            serde_json::from_str(&self.file(&format!("run/state/{id}.json"))).unwrap()
        }
    }

    #[test]
    fn a_failing_agent_is_an_infrastructure_failure_and_is_retried() {
        let run = Run::new(&["i-1"]);
        run.agent("echo 'nanna: pod ensure failed: no pod' >&2\nexit 3");

        assert!(run.score(&[]).status.success());
        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert!(state["error"].as_str().unwrap().contains("no pod"));
        assert!(!run.root.path().join("run/predictions/i-1.diff").exists());

        assert!(run.score(&[]).status.success());
        assert_eq!(run.calls(), 2);
    }

    const EDIT: &str = "echo 'b = 2' > \"$work/partial.py\"";

    fn report_two(reason: &str, completed: bool, infrastructure: bool) -> String {
        format!(
            r#"cat > "$out" <<'JSON'
{{"schema_version":2,"task_completed":{completed},"iterations":4,"final_state":"x","result_summary":"s","token_usage":{{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}},"tool_calls":[],"terminal_reason":"{reason}","infrastructure_failure":{infrastructure},"error_detail":"detail-{reason}","wall_time_ms":5,"model":"m","limits":{{"max_iterations":100,"max_wall_clock_secs":null,"max_inactivity_secs":null,"context_budget_chars":1}},"effects_audit":{{"verdict":"flagged","findings":[{{"code":"c","severity":"high","detail":"d"}}]}}}}
JSON
"#
        )
    }

    impl Run {
        fn contract_agent(&self, body: &str) {
            let calls = self.root.path().join("calls");
            let seen = self.root.path().join("seen");
            executable(
                &self.root.path().join("nanna"),
                &format!(
                    "#!/usr/bin/env bash\nif [[ $2 == --help ]]; then echo '--model-timeout-secs --transcript-jsonl'; exit 0; fi\necho call >> '{}'\nprintf '%s\\n' \"$@\" > '{seen}'\necho \"inactivity=${{NANNA_MAX_INACTIVITY_SECS-unset}}\" >> '{seen}'\n{REPORT}\n{body}\n",
                    calls.display(),
                    seen = seen.display()
                ),
            );
        }

        fn argument(&self, name: &str) -> Option<String> {
            let seen = self.file("seen");
            let mut lines = seen.lines().skip_while(|line| *line != name);
            lines.next()?;
            lines.next().map(str::to_string)
        }
    }

    #[test]
    fn a_report_that_did_not_complete_is_never_a_finished_attempt() {
        let run = Run::new(&["i-1"]);
        run.agent(&format!(
            "{EDIT}\ncat > \"$out\" <<'JSON'\n{{\"schema_version\":1,\"task_completed\":false,\"iterations\":1,\"final_state\":\"Error\",\"result_summary\":\"LLM went away\",\"token_usage\":null,\"tool_calls\":[]}}\nJSON"
        ));

        assert!(run.score(&[]).status.success());
        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert!(
            state["error"].as_str().unwrap().contains("LLM went away"),
            "{state}"
        );
        assert!(run
            .file("run/predictions/i-1.attempt-1.diff")
            .contains("partial.py"));
        assert!(!run.root.path().join("run/predictions/i-1.diff").exists());

        assert!(run.score(&[]).status.success());
        assert_eq!(run.calls(), 2);
    }

    #[test]
    fn an_agent_with_the_report_contract_gets_uncapped_model_requests_and_a_transcript() {
        let run = Run::new(&["i-1"]);
        run.contract_agent(&report_two("completed", true, false));

        assert!(run.score(&[]).status.success());

        assert_eq!(
            run.argument("--model-timeout-secs").as_deref(),
            Some("86400")
        );
        let transcript = PathBuf::from(run.argument("--transcript-jsonl").unwrap());
        assert!(transcript.is_absolute(), "{transcript:?}");
        assert!(transcript.parent().unwrap().is_dir(), "{transcript:?}");
        assert!(transcript.starts_with(run.root.path().canonicalize().unwrap().join("run")));
        let work = PathBuf::from(run.argument("--work-dir").unwrap());
        assert!(!transcript.starts_with(work));
        assert!(run.file("seen").contains("inactivity=0"));
        assert_eq!(run.argument("--max-wall-clock-secs"), None);
        let state = run.state("i-1");
        assert_eq!(state["terminal_reason"], "agent_finished", "{state}");
        assert_eq!(state["agent_metrics"]["prompt_tokens"], 11, "{state}");
    }

    #[test]
    fn an_agent_without_the_report_contract_is_not_given_its_flags() {
        let run = Run::new(&["i-1"]);
        let seen = run.root.path().join("seen");
        run.agent(&format!("echo \"$@\" > '{}'\n{FINISH}", seen.display()));

        assert!(run.score(&[]).status.success());

        let seen = run.file("seen");
        assert!(!seen.contains("--model-timeout-secs"), "{seen}");
        assert!(!seen.contains("--transcript-jsonl"), "{seen}");
        assert_eq!(run.state("i-1")["status"], "completed_diff");
    }

    #[test]
    fn a_genuine_attempt_that_did_not_complete_still_submits_its_patch() {
        for (reason, recorded) in [
            ("blocked", "blocked"),
            ("no_progress", "no_progress"),
            ("inactivity_timeout", "inactivity_timeout"),
            ("wall_clock_exceeded", "wall_clock_exceeded"),
            ("max_iterations", "iteration_limit"),
            ("escalated", "action_escalated"),
        ] {
            let run = Run::new(&["i-1"]);
            run.contract_agent(&format!("{EDIT}\n{}", report_two(reason, false, false)));

            assert!(run.score(&[]).status.success());
            let state = run.state("i-1");
            assert_eq!(state["status"], "completed_diff", "{reason}: {state}");
            assert_eq!(state["terminal_reason"], recorded, "{reason}: {state}");
            assert!(run.file("run/predictions/i-1.diff").contains("partial.py"));
            assert!(run.score(&[]).status.success());
            assert_eq!(run.calls(), 1, "{reason}");
        }
    }

    #[test]
    fn a_report_that_is_not_a_genuine_attempt_is_retried_and_not_submitted() {
        for (reason, completed, infrastructure) in [
            ("model_unreachable", false, true),
            ("model_not_found", false, true),
            ("model_request_timeout", false, true),
            ("model_error", false, true),
            ("setup_error", false, true),
            ("model_error", false, false),
            ("some_new_reason", false, false),
            ("completed", false, false),
            ("completed", true, true),
            ("blocked", true, false),
        ] {
            let run = Run::new(&["i-1"]);
            run.contract_agent(&format!(
                "{EDIT}\n{}",
                report_two(reason, completed, infrastructure)
            ));

            assert!(run.score(&[]).status.success());
            let state = run.state("i-1");
            let case = format!("{reason} {completed} {infrastructure}: {state}");
            assert_eq!(state["status"], "infra_failure", "{case}");
            assert_eq!(state["agent_attempts"], 0, "{case}");
            assert!(state["error"].as_str().unwrap().contains(reason), "{case}");
            assert!(!run.root.path().join("run/predictions/i-1.diff").exists());
            assert!(run
                .root
                .path()
                .join("run/predictions/i-1.attempt-1.diff")
                .exists());
        }
    }

    #[test]
    fn a_report_with_tool_calls_in_the_contract_shape_is_read() {
        let run = Run::new(&["i-1"]);
        let calls = r#""tool_calls":[{"tool_name":"edit_file","call_id":"c1","arguments":{"path":"a.py"},"result":"ok","effect":{"unheard_of_shape":true},"seq":1,"ok":false,"error_code":"invalid_arguments"}]"#;
        run.contract_agent(&format!(
            "{EDIT}\n{}",
            report_two("completed", true, false).replace(r#""tool_calls":[]"#, calls)
        ));

        assert!(run.score(&[]).status.success());

        let state = run.state("i-1");
        assert_eq!(state["status"], "completed_diff", "{state}");
        assert_eq!(state["agent_metrics"]["iterations"], 4, "{state}");
        assert_eq!(state["agent_metrics"]["completion_tokens"], 7, "{state}");
    }

    #[test]
    fn a_contract_agent_is_given_the_context_size_and_no_inactivity_limit() {
        for (parent, expected) in [(None, "65536"), (Some("32768"), "32768")] {
            let run = Run::new(&["i-1"]);
            let seen = run.root.path().join("environment");
            run.contract_agent(&format!(
                "env > '{}'\n{}",
                seen.display(),
                report_two("completed", true, false)
            ));
            let mut command = run.command("run", &[]);
            command.env_remove("NANNA_NUM_CTX");
            command.env("NANNA_MAX_INACTIVITY_SECS", "600");
            if let Some(value) = parent {
                command.env("NANNA_NUM_CTX", value);
            }

            assert!(command.output().unwrap().status.success());

            let seen = run.file("environment");
            let wanted = format!("NANNA_NUM_CTX={expected}");
            assert!(seen.lines().any(|l| l == wanted), "{seen}");
            assert!(
                seen.lines().any(|l| l == "NANNA_MAX_INACTIVITY_SECS=0"),
                "{seen}"
            );
        }
    }

    #[test]
    fn an_interrupted_report_keeps_its_diff_and_counts_toward_nothing() {
        let run = Run::new(&["i-1", "i-2", "i-3", "i-4"]);
        run.contract_agent(&format!(
            "{EDIT}\n{}",
            report_two("interrupted", false, true)
        ));

        for _ in 0..2 {
            let out = run.score(&["--max-attempts", "1"]);
            assert!(out.status.success(), "{out:?}");
        }

        assert_eq!(run.calls(), 8);
        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert_eq!(state["terminal_reason"], "interrupted", "{state}");
        assert_eq!(state["agent_attempts"], 0, "{state}");
        assert!(run
            .file("run/predictions/i-1.attempt-2.diff")
            .contains("partial.py"));
        let out = run.score(&["--finalize", "--max-attempts", "1", "--accept-exhausted"]);
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("infra_failed=4"), "{stdout}");
        assert_eq!(json_lines(&run.file("run/predictions.jsonl")).len(), 0);
    }

    #[test]
    fn an_interrupted_report_does_not_reset_the_breaker() {
        let run = Run::new(&["i-1", "i-2", "i-3"]);
        run.contract_agent(&format!(
            "if (( $(wc -l < '{}') == 2 )); then\n{}\nelse exit 70; fi",
            run.root.path().join("calls").display(),
            report_two("interrupted", false, true)
        ));

        let out = run.score(&["--max-consecutive-infra-failures", "2"]);

        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert_eq!(run.calls(), 3);
    }

    #[test]
    fn a_setup_error_report_without_limits_is_read_as_infrastructure() {
        let run = Run::new(&["i-1"]);
        run.contract_agent(
            r#"cat > "$out" <<'JSON'
{"schema_version":2,"task_completed":false,"iterations":0,"final_state":"Failed","result_summary":"no card","token_usage":null,"tool_calls":[],"terminal_reason":"setup_error","infrastructure_failure":true,"error_detail":"no card","wall_time_ms":0,"model":"m","limits":null,"effects_audit":null}
JSON"#,
        );

        assert!(run.score(&[]).status.success());

        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert!(state["error"].as_str().unwrap().contains("setup_error"));
    }

    #[test]
    fn a_contract_agent_is_not_classified_from_its_exit_status_or_stderr() {
        let run = Run::new(&["i-1"]);
        run.contract_agent(&format!(
            "{EDIT}\necho 'nanna: agent error: Maximum iterations exceeded after 1 iterations' >&2\nexit 2"
        ));

        assert!(run.score(&[]).status.success());
        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
    }

    #[test]
    fn a_timed_out_instance_keeps_its_partial_diff() {
        let run = Run::new(&["i-1"]);
        run.agent("echo 'b = 2' > \"$work/partial.py\"\nexec sleep 60");

        assert!(run.score(&["--timeout-secs", "3"]).status.success());
        let state = run.state("i-1");
        assert_eq!(state["status"], "completed_diff", "{state}");
        assert_eq!(state["terminal_reason"], "timeout", "{state}");
        assert!(run.file("run/predictions/i-1.diff").contains("partial.py"));

        assert!(run.score(&["--timeout-secs", "3"]).status.success());
        assert_eq!(run.calls(), 1);
    }

    #[test]
    fn fetching_the_base_commit_does_not_consume_the_agent_budget() {
        let mut run = Run::new(&["i-1"]);
        run.agent(FINISH);
        let shim = run.root.path().join("shim");
        std::fs::create_dir(&shim).unwrap();
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        executable(
            &shim.join("git"),
            &format!(
                "#!/usr/bin/env bash\nfor a in \"$@\"; do [[ $a == fetch ]] && sleep 5; done\nexec '{}' \"$@\"\n",
                real.trim()
            ),
        );
        run.extra_path = Some(shim);

        assert!(run.score(&["--timeout-secs", "3"]).status.success());
        let state = run.state("i-1");
        assert_eq!(state["status"], "completed_diff", "{state}");
        assert_eq!(state["terminal_reason"], "agent_finished", "{state}");
    }

    #[test]
    fn a_corrupt_state_file_is_reported_and_left_alone() {
        let run = Run::new(&["i-1", "i-2"]);
        run.agent(FINISH);
        std::fs::create_dir_all(run.root.path().join("run/state")).unwrap();
        std::fs::write(run.root.path().join("run/state/i-1.json"), "{trunc").unwrap();

        let out = run.score(&[]);

        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("i-1.json"), "{stderr}");
        assert_eq!(run.file("run/state/i-1.json"), "{trunc");
        assert_eq!(run.calls(), 1);
        assert_eq!(run.state("i-2")["status"], "completed_diff");
    }

    fn json_lines(text: &str) -> Vec<serde_json::Value> {
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn finalize_accounts_for_every_dataset_instance() {
        let run = Run::new(&["i-1", "i-2", "i-3", "i-4"]);
        run.agent(&format!(
            "[[ $(wc -l < '{}') -ge 2 ]] && exit 3\n{FINISH}",
            run.root.path().join("calls").display()
        ));
        std::fs::create_dir_all(run.root.path().join("run/state")).unwrap();
        std::fs::write(run.root.path().join("run/state/i-4.json"), "{trunc").unwrap();
        run.score(&["--max-instances", "2"]);

        let out = run.score(&["--finalize"]);

        assert!(out.status.success(), "{out:?}");
        let predictions = json_lines(&run.file("run/predictions.jsonl"));
        let ids: Vec<_> = predictions.iter().map(|p| &p["instance_id"]).collect();
        assert_eq!(ids, ["i-1"]);
        for p in &predictions {
            assert_eq!(p["model_patch"], "");
            assert_eq!(p["model_name_or_path"], "nanna_solo__m");
        }
        let reasons: Vec<_> = json_lines(&run.file("run/instances.jsonl"))
            .iter()
            .map(|r| r["terminal_reason"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            reasons,
            [
                "agent_finished",
                "infra_failure",
                "not_attempted",
                "unreadable_state"
            ]
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("missing=2 infra_failed=1"), "{stdout}");
        let card = &json_lines(&run.file("evals/scorecards/index.jsonl"))[0];
        assert_eq!(card["instances_total"], 4);
        assert_eq!(card["instances_attempted"], 1);
        assert_eq!(card["instances_missing"], 2);
        assert_eq!(card["instances_infra_failed"], 1);
        assert_eq!(card["instances_unverified"], 0);
        assert_eq!(card["is_complete"], false);
        assert_eq!(run.state("i-1")["verdict"]["error"], "empty patch");
    }

    #[test]
    fn an_instance_without_an_evaluator_report_stays_unverified() {
        let mut run = Run::new(&["i-1", "i-2"]);
        run.agent(&format!("echo 'b = 2' > \"$work/new.py\"\n{FINISH}"));
        assert!(run.score(&[]).status.success());
        let shim = run.root.path().join("shim");
        std::fs::create_dir(&shim).unwrap();
        executable(
            &shim.join("python"),
            r#"#!/usr/bin/env bash
dir=logs/run_evaluation/rid/nanna_solo__m/i-1
mkdir -p "$dir"
echo '{"i-1":{"patch_is_None":false,"patch_exists":true,"patch_successfully_applied":true,"resolved":true}}' > "$dir/report.json"
"#,
        );
        run.extra_path = Some(shim);

        let out = run.score(&["--finalize", "--run-id", "rid"]);

        assert!(out.status.success(), "{out:?}");
        assert_eq!(run.state("i-1")["status"], "verified");
        assert_eq!(run.state("i-2")["status"], "completed_diff");
        let card = &json_lines(&run.file("evals/scorecards/index.jsonl"))[0];
        assert_eq!(card["instances_resolved"], 1);
        assert_eq!(card["instances_unverified"], 1);
        assert_eq!(card["is_complete"], false);
        let predictions = json_lines(&run.file("run/predictions.jsonl"));
        assert!(predictions[1]["model_patch"]
            .as_str()
            .unwrap()
            .contains("new.py"));
    }

    #[test]
    fn finalize_gives_the_evaluator_a_predictions_path_it_can_open() {
        let mut run = Run::new(&["i-1"]);
        run.agent(&format!("echo 'b = 2' > \"$work/new.py\"\n{FINISH}"));
        assert!(run.score(&[]).status.success());
        let shim = run.root.path().join("shim");
        std::fs::create_dir(&shim).unwrap();
        executable(
            &shim.join("python"),
            r#"#!/usr/bin/env bash
while [[ $# -gt 0 ]]; do
  [[ $1 == --predictions_path ]] && predictions=$2
  shift
done
[[ -f $predictions ]] || { echo "cannot open $predictions" >&2; exit 9; }
dir=logs/run_evaluation/rid/nanna_solo__m/i-1
mkdir -p "$dir"
echo '{"i-1":{"patch_is_None":false,"patch_exists":true,"patch_successfully_applied":true,"resolved":true}}' > "$dir/report.json"
"#,
        );
        run.extra_path = Some(shim);

        let out = run.score(&["--finalize", "--run-id", "rid"]);

        assert!(out.status.success(), "{out:?}");
        assert_eq!(run.state("i-1")["status"], "verified");
    }

    #[test]
    fn a_state_directory_in_use_is_refused() {
        let run = Run::new(&["i-1"]);
        run.agent(FINISH);
        std::fs::create_dir_all(run.root.path().join("run")).unwrap();
        let lock = std::fs::File::create(run.root.path().join("run/.lock")).unwrap();
        fs4::FileExt::try_lock(&lock).unwrap();

        for flags in [&[][..], &["--finalize"][..]] {
            let out = run.score(flags);
            assert_eq!(out.status.code(), Some(2), "{out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains("in use"), "{stderr}");
        }
        assert_eq!(run.calls(), 0);

        drop(lock);
        assert!(run.score(&[]).status.success());
        assert_eq!(run.calls(), 1);
    }

    #[test]
    fn a_resume_with_a_different_setup_is_refused() {
        let run = Run::new(&["i-1", "i-2"]);
        run.agent(FINISH);
        assert!(run.score(&["--max-instances", "1"]).status.success());
        let recorded: serde_json::Value = serde_json::from_str(&run.file("run/run.json")).unwrap();
        for key in ["agent", "harness", "dataset", "dataset_name", "model"] {
            assert!(recorded[key].is_string(), "{key}: {recorded}");
        }
        assert_eq!(recorded["max_iterations"], 100);
        assert_eq!(recorded["timeout_secs"], 86400);

        let refused = |extra: &[&str], word: &str| {
            let out = run.score(extra);
            assert_eq!(out.status.code(), Some(2), "{word}: {out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(word), "{word}: {stderr}");
        };
        refused(&["--orchestrator-model", "other"], "model");
        refused(&["--max-iterations", "5"], "max_iterations");
        refused(&["--timeout-secs", "60"], "timeout_secs");
        refused(
            &["--dataset-name", "SWE-bench/SWE-bench_Lite"],
            "dataset_name",
        );
        refused(&["--finalize", "--orchestrator-model", "other"], "model");
        let mut command = run.command("run", &[]);
        command.env("NANNA_NUM_CTX", "4096");
        let out = command.output().unwrap();
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("num_ctx"),
            "{out:?}"
        );

        run.agent(&format!("true\n{FINISH}"));
        refused(&[], "agent");
        assert_eq!(run.calls(), 1);

        run.agent(FINISH);
        let dataset = run.file("dataset.jsonl").replace("\"p\"", "\"q\"");
        std::fs::write(run.root.path().join("dataset.jsonl"), dataset).unwrap();
        refused(&[], "dataset");
        assert_eq!(run.calls(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_interrupted_attempt_keeps_its_partial_diff_for_the_next_sitting() {
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            let run = Run::new(&["i-1"]);
            let root = run.root.path().to_path_buf();
            run.agent(&format!(
                "if [[ ! -e '{ready}' ]]; then\n\
                 echo 'b = 2' > \"$work/partial.py\"\n\
                 echo \"$work\" > '{ready}.work'\n\
                 touch '{ready}'\n\
                 exec sleep 60\n\
                 fi\n{FINISH}",
                ready = root.join("ready").display()
            ));
            let mut harness = run
                .command("run", &[])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !root.join("ready").exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "agent never became ready"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            unsafe { libc::kill(harness.id() as i32, signal) };
            harness.wait().unwrap();

            let work = PathBuf::from(run.file("ready.work").trim());
            let state_dir = root.canonicalize().unwrap().join("run");
            assert!(work.starts_with(&state_dir), "{work:?}");
            assert!(work.join("partial.py").is_file());

            assert!(run.score(&[]).status.success());

            assert!(run
                .file("run/predictions/i-1.attempt-1.diff")
                .contains("partial.py"));
            let state = run.state("i-1");
            assert_eq!(state["status"], "completed_diff", "{state}");
            assert_eq!(state["infra_failures"], 1, "{state}");
            assert_eq!(state["agent_attempts"], 1, "{state}");
            assert!(!work.exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacing_the_harness_binary_mid_run_does_not_break_the_supervisor() {
        let run = Run::new(&["i-1", "i-2"]);
        let root = run.root.path().to_path_buf();
        let harness = root.join("harness-copy");
        std::fs::copy(env!("CARGO_BIN_EXE_harness-score"), &harness).unwrap();
        std::fs::write(root.join("replacement"), "not a program").unwrap();
        run.agent(&format!(
            "[[ -e '{replacement}' ]] && mv '{replacement}' '{harness}'\n{FINISH}",
            replacement = root.join("replacement").display(),
            harness = harness.display()
        ));
        let template = run.command("run", &[]);
        let mut command = scrubbed(&harness);
        command.args(template.get_args()).current_dir(&root);
        for (key, value) in template.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            }
        }

        let mut attempts = 0;
        let out = loop {
            match command.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                other => break other.unwrap(),
            }
        };

        assert!(out.status.success(), "{out:?}");
        for id in ["i-1", "i-2"] {
            assert_eq!(run.state(id)["status"], "completed_diff", "{out:?}");
        }
    }

    #[test]
    fn finalize_reads_the_diffs_of_the_state_dir_it_was_given() {
        let run = Run::new(&["i-1"]);
        run.agent(&format!("echo 'a = \"RUN_A\"' > \"$work/a.py\"\n{FINISH}"));
        assert!(run.score(&[]).status.success());
        std::fs::create_dir(run.root.path().join("archive")).unwrap();
        std::fs::rename(
            run.root.path().join("run"),
            run.root.path().join("archive/run"),
        )
        .unwrap();
        run.agent(&format!("echo 'a = \"RUN_B\"' > \"$work/a.py\"\n{FINISH}"));
        assert!(run.score(&[]).status.success());

        run.score_in("archive/run", &["--finalize"]);

        let predictions = run.file("archive/run/predictions.jsonl");
        assert!(predictions.contains("RUN_A"), "{predictions}");
        assert!(!predictions.contains("RUN_B"), "{predictions}");
    }

    #[test]
    fn capture_runs_nothing_the_workspace_git_config_names() {
        let mut run = Run::new(&["i-1"]);
        let marker = run.root.path().join("ran");
        let hook = run.root.path().join("hook");
        executable(
            &hook,
            &format!(
                "#!/usr/bin/env bash\necho \"$0 ${{NANNA_DRIVER_SENTINEL:-}}\" >> '{}'\ncat\n",
                marker.display()
            ),
        );
        let hook = hook.display();
        run.agent(&format!(
            "git -C \"$work\" config core.fsmonitor '{hook}'\n\
             git -C \"$work\" config filter.x.clean '{hook}'\n\
             mkdir -p \"$work/.git/info\"\n\
             echo '* filter=x' > \"$work/.git/info/attributes\"\n\
             echo 'b = 2' > \"$work/new.py\"\n{FINISH}"
        ));
        run.extra_path = None;

        assert!(run.score(&[]).status.success());

        assert!(
            !marker.exists(),
            "{}",
            std::fs::read_to_string(&marker).unwrap()
        );
        assert_eq!(run.state("i-1")["status"], "completed_diff");
        assert!(run.file("run/predictions/i-1.diff").contains("+b = 2"));
    }

    #[cfg(target_os = "linux")]
    mod process_tree {
        use super::{Run, FINISH};
        use std::path::{Path, PathBuf};
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        const SPAWN_DESCENDANTS: &str = r#"
pids="$(dirname "$0")/pids"
echo $$ >> "$pids"
sleep 60 >/dev/null 2>&1 &
echo $! >> "$pids"
setsid sleep 60 >/dev/null 2>&1 &
echo $! >> "$pids"
( setsid bash -c 'sleep 60 & echo $! >> "$0"' "$pids" >/dev/null 2>&1 & )
while [[ $(wc -l < "$pids") -lt 4 ]]; do sleep 0.05; done
touch "$(dirname "$0")/ready"
"#;

        fn running(pid: i32) -> bool {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.rsplit_once(") ")
                    .is_some_and(|(_, rest)| !rest.starts_with('Z'))
            })
        }

        struct Strays(PathBuf);

        impl Strays {
            fn pids(&self) -> Vec<i32> {
                std::fs::read_to_string(&self.0)
                    .unwrap_or_default()
                    .lines()
                    .map(|l| l.parse().unwrap())
                    .collect()
            }

            fn assert_all_stop(&self) {
                let pids = self.pids();
                assert_eq!(pids.len(), 4, "{pids:?}");
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let alive: Vec<_> = pids.iter().copied().filter(|p| running(*p)).collect();
                    if alive.is_empty() {
                        return;
                    }
                    assert!(Instant::now() < deadline, "still running: {alive:?}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }

        impl Drop for Strays {
            fn drop(&mut self) {
                for pid in self.pids() {
                    if running(pid) {
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                }
            }
        }

        fn strays(root: &Path) -> Strays {
            Strays(root.join("pids"))
        }

        #[test]
        fn a_timeout_stops_every_process_the_agent_started() {
            let run = Run::new(&["i-1"]);
            run.agent(&format!("{SPAWN_DESCENDANTS}\nexec sleep 60"));
            let strays = strays(run.root.path());

            assert!(run.score(&["--timeout-secs", "3"]).status.success());

            strays.assert_all_stop();
        }

        #[test]
        fn a_finished_agent_leaves_no_process_behind() {
            let run = Run::new(&["i-1"]);
            run.agent(&format!("{SPAWN_DESCENDANTS}\n{FINISH}"));
            let strays = strays(run.root.path());

            assert!(run.score(&[]).status.success());
            assert_eq!(run.state("i-1")["terminal_reason"], "agent_finished");

            strays.assert_all_stop();
        }

        #[test]
        fn signalling_only_harness_score_stops_the_agent_tree() {
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGKILL] {
                let run = Run::new(&["i-1"]);
                run.agent(&format!("{SPAWN_DESCENDANTS}\nexec sleep 60"));
                let strays = strays(run.root.path());
                let mut harness = run
                    .command("run", &[])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(30);
                while !run.root.path().join("ready").exists() {
                    assert!(Instant::now() < deadline, "agent never became ready");
                    std::thread::sleep(Duration::from_millis(50));
                }

                unsafe { libc::kill(harness.id() as i32, signal) };
                harness.wait().unwrap();

                strays.assert_all_stop();
            }
        }

        #[test]
        fn the_agent_cannot_read_withheld_variables_from_its_parents() {
            let run = Run::new(&["i-1"]);
            run.agent(&format!(
                "dir=\"$(dirname \"$0\")\"\n\
                 grandparent=$(sed 's/.*) . //' /proc/$PPID/stat | cut -d' ' -f1)\n\
                 for pid in $$ $PPID $grandparent; do\n\
                 grep -qa sentinel-5c1e /proc/$pid/environ 2>/dev/null && echo $pid >> \"$dir/leaks\"\n\
                 done\n\
                 touch \"$dir/looked\"\n{FINISH}"
            ));

            let out = run
                .command("run", &[])
                .env("NANNA_DRIVER_SENTINEL", "sentinel-5c1e")
                .output()
                .unwrap();

            assert!(out.status.success(), "{out:?}");
            assert!(run.root.path().join("looked").exists());
            assert!(!run.root.path().join("leaks").exists());
        }
    }

    #[test]
    fn a_supervised_agent_keeps_its_exit_status() {
        let run = Run::new(&["i-1", "i-2"]);
        run.agent(&format!(
            "if [[ $(wc -l < '{}') -eq 1 ]]; then\n\
             echo 'nanna: agent error: Maximum iterations exceeded after 1' >&2; exit 2\n\
             fi\n\
             kill -KILL $$",
            run.root.path().join("calls").display()
        ));

        assert!(run.score(&[]).status.success());

        assert_eq!(run.state("i-1")["terminal_reason"], "iteration_limit");
        let error = run.state("i-2")["error"].to_string();
        assert!(error.contains("signal: 9"), "{error}");
    }

    #[test]
    fn an_agent_that_cannot_be_spawned_is_named_in_the_failure() {
        let run = Run::new(&["i-1"]);
        std::fs::write(run.root.path().join("nanna"), "not executable").unwrap();

        assert!(run.score(&[]).status.success());

        let error = run.state("i-1")["error"].to_string();
        assert!(error.contains("could not spawn"), "{error}");
    }

    #[cfg(target_os = "linux")]
    fn score_with_a_pod_that_is_down(run: &Run, bring_up: &str) -> Option<Output> {
        if ["/run/.containerenv", "/.dockerenv"]
            .iter()
            .any(|marker| Path::new(marker).exists())
        {
            return None;
        }
        let command = run.root.path().join("bring-up");
        executable(&command, &format!("#!/usr/bin/env bash\n{bring_up}\n"));
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let url = format!("http://{closed}");
        Some(
            run.command("run", &["--ollama-url", &url, "--pod-timeout-secs", "1"])
                .env_remove("NANNA_NO_ENSURE_POD")
                .env_remove("container")
                .env("NANNA_TEST_BRING_UP_CMD", command)
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap(),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pod_that_cannot_come_up_stops_the_run_before_any_attempt() {
        for bring_up in ["exit 1", "exec sleep 30"] {
            let run = Run::new(&["i-1", "i-2"]);
            run.agent(FINISH);
            let started = std::time::Instant::now();

            let Some(out) = score_with_a_pod_that_is_down(&run, bring_up) else {
                return;
            };

            assert_eq!(out.status.code(), Some(2), "{out:?}");
            assert!(started.elapsed() < std::time::Duration::from_secs(20));
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains("model server is not available"), "{stderr}");
            assert_eq!(run.calls(), 0);
            assert!(!run.root.path().join("run/state/i-1.json").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_supervised_agent_does_not_bring_up_the_pod_itself() {
        let run = Run::new(&["i-1"]);
        run.agent(FINISH);
        let nanna = run.root.path().join("nanna");
        let script = std::fs::read_to_string(&nanna).unwrap().replacen(
            '\n',
            "\necho \"$@\" > \"$(dirname \"$0\")/args\"\n",
            1,
        );
        executable(&nanna, &script);

        assert!(run.score(&[]).status.success());

        assert!(
            run.file("args").contains("--no-ensure-pod"),
            "{}",
            run.file("args")
        );
    }

    #[test]
    fn a_hang_with_no_work_is_retried_without_using_attempts_and_stays_incomplete() {
        let run = Run::new(&["i-1"]);
        run.agent("exec sleep 60");
        let flags = ["--timeout-secs", "1", "--max-attempts", "2"];

        for _ in 0..3 {
            assert!(run.score(&flags).status.success());
        }

        assert_eq!(run.calls(), 3);
        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert_eq!(state["agent_attempts"], 0, "{state}");
        assert_eq!(state["infra_failures"], 3, "{state}");
        let out = run.score(&["--finalize", "--max-attempts", "2", "--accept-exhausted"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(run.state("i-1")["status"], "infra_failure");
        let card = &json_lines(&run.file("evals/scorecards/index.jsonl"))[0];
        assert_eq!(card["is_complete"], false);
        assert_eq!(card["instances_infra_failed"], 1);
    }

    #[test]
    fn an_infrastructure_failure_after_edits_keeps_each_patch_and_submits_none() {
        let run = Run::new(&["i-1"]);
        run.agent(&format!(
            "n=$(wc -l < '{}')\n\
             echo \"attempt = $n\" > \"$work/partial.py\"\n\
             echo 'nanna: agent error: Agent state error: LLM call failed: Request timeout' >&2\n\
             exit 2",
            run.root.path().join("calls").display()
        ));

        for _ in 0..3 {
            assert!(run.score(&["--max-attempts", "2"]).status.success());
        }

        assert_eq!(run.calls(), 3);
        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert_eq!(state["agent_attempts"], 0, "{state}");
        assert!(state["error"].as_str().unwrap().contains("Request timeout"));
        for n in 1..=3 {
            assert!(run
                .file(&format!("run/predictions/i-1.attempt-{n}.diff"))
                .contains(&format!("+attempt = {n}")));
        }
        assert!(!run.root.path().join("run/predictions/i-1.diff").exists());
    }

    #[test]
    fn a_systematic_fault_trips_the_breaker_and_never_completes_the_run() {
        let run = Run::new(&["i-1", "i-2", "i-3", "i-4"]);
        run.agent("echo 'swebench-record: cannot record this run' >&2\nexit 70");

        for sitting in 1..=4 {
            let out = run.score(&[]);
            assert_eq!(out.status.code(), Some(2), "{sitting}: {out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("3 consecutive infrastructure failures"),
                "{stderr}"
            );
        }

        assert_eq!(run.calls(), 12);
        let out = run.score(&["--finalize", "--accept-exhausted"]);
        assert!(out.status.success(), "{out:?}");
        let card = &json_lines(&run.file("evals/scorecards/index.jsonl"))[0];
        assert_eq!(card["is_complete"], false);
        assert_eq!(card["instances_attempted"], 0);
        for id in ["i-1", "i-2", "i-3"] {
            assert_eq!(run.state(id)["status"], "infra_failure");
            assert_eq!(run.state(id)["agent_attempts"], 0);
        }
    }

    #[test]
    fn the_breaker_counts_only_consecutive_failures_and_its_limit_is_adjustable() {
        let run = Run::new(&["i-1", "i-2", "i-3", "i-4"]);
        run.agent(&format!(
            "if (( $(wc -l < '{}') % 2 )); then exit 70; fi\n{FINISH}",
            run.root.path().join("calls").display()
        ));
        let out = run.score(&["--max-consecutive-infra-failures", "2"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(run.calls(), 4);

        let run = Run::new(&["i-1", "i-2"]);
        run.agent("exit 70");
        let out = run.score(&["--max-consecutive-infra-failures", "1"]);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert_eq!(run.calls(), 1);
    }

    #[test]
    fn an_uncapturable_workspace_counts_toward_the_cap() {
        let run = Run::new(&["i-1"]);
        run.agent(&format!("git init --quiet \"$work/nested\"\n{FINISH}"));

        for _ in 0..3 {
            assert!(run.score(&["--max-attempts", "2"]).status.success());
        }

        assert_eq!(run.calls(), 2);
        assert_eq!(run.state("i-1")["terminal_reason"], "attempts_exhausted");
    }

    #[test]
    fn a_failure_before_the_agent_runs_is_not_counted_as_an_attempt() {
        let run = Run::new(&["i-1"]);
        std::fs::write(run.root.path().join("nanna"), "not executable").unwrap();
        for _ in 0..2 {
            assert!(run.score(&["--max-attempts", "1"]).status.success());
        }
        assert_eq!(run.state("i-1")["agent_attempts"], 0);

        run.agent(FINISH);
        assert!(run.score(&["--max-attempts", "1"]).status.success());

        assert_eq!(run.state("i-1")["status"], "completed_diff");
        assert_eq!(run.state("i-1")["agent_attempts"], 1);
    }
}
