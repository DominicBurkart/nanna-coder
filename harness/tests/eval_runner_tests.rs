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
fn harness_score_defaults_to_swebench_verified() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_harness-score"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("[default: princeton-nlp/SWE-bench_Verified]"),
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
                    "#!/usr/bin/env bash\necho call >> '{}'\n{REPORT}\n{body}\n",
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
        assert_eq!(ids, ["i-1", "i-2", "i-3", "i-4"]);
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

    fn card(run: &Run, row: usize) -> serde_json::Value {
        json_lines(&run.file("evals/scorecards/index.jsonl"))[row].clone()
    }

    #[test]
    fn an_agent_that_never_produces_work_is_retried_to_a_cap_and_stays_incomplete() {
        let run = Run::new(&["i-1"]);
        run.agent("exec sleep 60");
        let flags = ["--timeout-secs", "1", "--max-attempts", "2"];

        for _ in 0..3 {
            assert!(run.score(&flags).status.success());
        }

        assert_eq!(run.calls(), 2);
        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert_eq!(state["terminal_reason"], "attempts_exhausted", "{state}");
        assert_eq!(state["agent_attempts"], 2, "{state}");
        assert!(run
            .score(&["--finalize", "--max-attempts", "2"])
            .status
            .success());
        assert_eq!(card(&run, 0)["is_complete"], false);
        assert_eq!(card(&run, 0)["instances_exhausted"], 1);

        let out = run.score(&["--finalize", "--max-attempts", "2", "--accept-exhausted"]);

        assert!(out.status.success(), "{out:?}");
        assert_eq!(card(&run, 1)["is_complete"], true);
        assert_eq!(card(&run, 1)["instances_exhausted"], 1);
        assert_eq!(card(&run, 1)["instances_resolved"], 0);
        assert_eq!(run.state("i-1")["verdict"]["resolved"], false);
    }

    #[test]
    fn a_failure_after_edits_keeps_each_patch_and_submits_the_last_one_at_the_cap() {
        let run = Run::new(&["i-1"]);
        run.agent(&format!(
            "n=$(wc -l < '{}')\n\
             echo \"attempt = $n\" > \"$work/partial.py\"\n\
             echo 'nanna: agent error: Agent state error: LLM call failed: Request timeout' >&2\n\
             exit 2",
            run.root.path().join("calls").display()
        ));

        assert!(run.score(&["--max-attempts", "2"]).status.success());

        let state = run.state("i-1");
        assert_eq!(state["status"], "infra_failure", "{state}");
        assert_eq!(state["agent_attempts"], 1, "{state}");
        assert!(state["error"].as_str().unwrap().contains("Request timeout"));
        assert!(run
            .file("run/predictions/i-1.attempt-1.diff")
            .contains("+attempt = 1"));

        for _ in 0..2 {
            assert!(run.score(&["--max-attempts", "2"]).status.success());
        }

        assert_eq!(run.calls(), 2);
        let state = run.state("i-1");
        assert_eq!(state["status"], "completed_diff", "{state}");
        assert_eq!(state["terminal_reason"], "attempts_exhausted", "{state}");
        assert!(run
            .file("run/predictions/i-1.diff")
            .contains("+attempt = 2"));
        assert!(run
            .file("run/predictions/i-1.attempt-1.diff")
            .contains("+attempt = 1"));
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
