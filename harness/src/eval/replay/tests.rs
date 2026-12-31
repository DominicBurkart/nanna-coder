use super::*;
use crate::sidecar::RunOutput;
use serde_json::json;
use std::sync::Mutex;

fn sh(dir: &Path, args: &[&str]) -> String {
    let mut full = vec![
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
    ];
    full.extend(args);
    git(dir, &full).unwrap()
}

struct Fixture {
    root: tempfile::TempDir,
    base: String,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        sh(&repo, &["init", "-q"]);
        std::fs::write(repo.join("file.txt"), "old\n").unwrap();
        sh(&repo, &["add", "-A"]);
        sh(&repo, &["commit", "-qm", "init"]);
        let base = sh(&repo, &["rev-parse", "HEAD"]);
        std::fs::create_dir(root.path().join("cases")).unwrap();
        Self { root, base }
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join("repo")
    }

    fn cases(&self) -> PathBuf {
        self.root.path().join("cases")
    }

    fn case(&self, name: &str, base: &str, task: &str) {
        let dir = self.cases().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base"), base).unwrap();
        std::fs::write(dir.join("task"), task).unwrap();
        std::fs::write(dir.join("check"), "true\n").unwrap();
    }

    fn loaded(&self) -> Vec<Case> {
        load_cases(&self.cases(), &self.repo()).unwrap()
    }

    fn settings(&self, repeat: usize) -> Settings {
        Settings {
            repo: self.repo(),
            out: self.root.path().join("out"),
            repeat,
            identity: "implementer".to_string(),
            model: "m".to_string(),
            audit_model: "a".to_string(),
            image: "img".to_string(),
        }
    }
}

const PATCH: &str = "diff --git a/file.txt b/file.txt
--- a/file.txt
+++ b/file.txt
@@ -1 +1 @@
-old
+new
";

fn completed(report: Value) -> Value {
    json!({ "isError": false, "content": [{ "type": "text", "text": report.to_string() }] })
}

fn raw(exit_code: Option<i32>, timed_out: bool) -> RawRun {
    RawRun {
        exit_code,
        timed_out,
        stdout: "out\n".to_string(),
        stderr: "err\n".to_string(),
    }
}

struct Scripted(Mutex<Vec<Result<Value, String>>>);

#[async_trait(?Send)]
impl Delegate for Scripted {
    async fn delegate(&self, _task: &str, _repo: &Path, _base: &str) -> Result<Value, String> {
        self.0.lock().unwrap().remove(0)
    }
}

struct ReadsTree;

impl Checks for ReadsTree {
    fn check(&self, tree: &Path, check_dir: &Path) -> Result<RawRun, String> {
        assert!(check_dir.join("check").is_file());
        let text = std::fs::read_to_string(tree.join("file.txt")).unwrap();
        Ok(raw(Some(i32::from(text != "new\n")), false))
    }
}

struct Broken;

impl Checks for Broken {
    fn check(&self, _tree: &Path, _check_dir: &Path) -> Result<RawRun, String> {
        Err("no container".to_string())
    }
}

#[test]
fn cases_load_sorted_with_resolved_bases_and_stray_files_ignored() {
    let fixture = Fixture::new();
    fixture.case("b", "HEAD\n", "second\n");
    fixture.case("a", &fixture.base, "first\n");
    std::fs::write(fixture.cases().join("README"), "x").unwrap();
    let cases = fixture.loaded();
    let names: Vec<_> = cases.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(cases[1].base, fixture.base);
    assert_eq!(cases[1].task, "second");
    assert_eq!(cases[0].check, b"true\n");
    assert_ne!(cases[0].digest, cases[1].digest);
}

#[test]
fn the_digest_separates_its_parts() {
    assert_ne!(digest("ab", "c", b""), digest("a", "bc", b""));
    assert_eq!(digest("a", "b", b"c"), digest("a", "b", b"c"));
    assert_eq!(digest("a", "b", b"c").len(), 64);
}

#[test]
fn unusable_case_directories_are_refused() {
    let fixture = Fixture::new();
    let load = || load_cases(&fixture.cases(), &fixture.repo());
    assert!(matches!(load(), Err(ReplayError::NoCases(_))));
    assert!(matches!(
        load_cases(&fixture.root.path().join("absent"), &fixture.repo()),
        Err(ReplayError::Io(..))
    ));
    fixture.case("x", "nope", "task");
    assert!(load().unwrap_err().to_string().contains("`nope`"));
    fixture.case("x", "--output=/tmp/x", "task");
    assert!(matches!(load(), Err(ReplayError::UnknownBase { .. })));
    fixture.case("x", &fixture.base, "  \n");
    assert!(matches!(load(), Err(ReplayError::EmptyTask(_))));
    std::fs::remove_file(fixture.cases().join("x/check")).unwrap();
    assert!(load().unwrap_err().to_string().contains("check"));
}

#[test]
fn git_reports_a_directory_it_cannot_run_in() {
    let error = git(Path::new("/nonexistent-nanna"), &["status"]).unwrap_err();
    assert!(error.starts_with("cannot run git"), "{error}");
}

#[test]
fn outcomes_are_read_from_every_result_shape() {
    let done = outcome(Ok(completed(json!({
        "changes_patch": "p", "iterations": 3, "token_usage": { "total_tokens": 9 }, "model_used": "u"
    }))));
    assert_eq!(done.patch.as_deref(), Some("p"));
    assert_eq!((done.iterations, done.tokens), (Some(3), Some(9)));
    assert_eq!(done.model.as_deref(), Some("u"));

    let unmetered = outcome(Ok(completed(
        json!({ "changes_patch": null, "token_usage": null }),
    )));
    assert_eq!(unmetered, TaskOutcome::default());

    let failed = outcome(Ok(json!({
        "isError": true,
        "content": [{ "text": "Max iterations\n\n{}" }],
        "structuredContent": {
            "diagnostics": { "iterations_completed": 7 },
            "token_usage": { "total_tokens": 11 }
        }
    })));
    assert_eq!((failed.iterations, failed.tokens), (Some(7), Some(11)));
    assert_eq!(
        failed.failure.as_deref(),
        Some("the task failed: Max iterations")
    );

    let cancelled = outcome(Ok(json!({
        "isError": true, "structuredContent": { "iterations_completed": 2 }
    })));
    assert_eq!((cancelled.iterations, cancelled.tokens), (Some(2), None));

    assert_eq!(
        outcome(Err("refused".to_string())).failure.as_deref(),
        Some("refused")
    );
    let garbled = outcome(Ok(json!({ "content": [{ "text": "not json" }] })));
    assert!(garbled.failure.unwrap().contains("not a report"));
}

#[test]
fn exit_codes_map_to_verdicts() {
    let verdict = |code, timed_out| judge(&raw(code, timed_out)).0;
    assert_eq!(verdict(Some(0), false), Verdict::Pass);
    assert_eq!(verdict(Some(1), false), Verdict::Fail);
    assert_eq!(verdict(Some(101), false), Verdict::Fail);
    for code in [125, 126, 127] {
        assert_eq!(verdict(Some(code), false), Verdict::Error);
    }
    assert_eq!(verdict(None, false), Verdict::Error);
    assert_eq!(verdict(None, true), Verdict::Fail);
}

#[test]
fn a_checkout_has_the_committed_line_endings_whatever_the_user_configured() {
    let fixture = Fixture::new();
    std::fs::write(fixture.repo().join(".gitattributes"), "* text=auto\n").unwrap();
    sh(&fixture.repo(), &["add", "-A"]);
    sh(&fixture.repo(), &["commit", "-qm", "attributes"]);
    for (key, value) in [("core.autocrlf", "true"), ("core.eol", "crlf")] {
        sh(&fixture.repo(), &["config", key, value]);
    }
    std::fs::remove_file(fixture.repo().join("file.txt")).unwrap();
    git(&fixture.repo(), &["checkout", "--", "file.txt"]).unwrap();
    let text = std::fs::read(fixture.repo().join("file.txt")).unwrap();
    assert_eq!(text, b"old\n");
}

#[test]
fn a_case_is_scored_on_a_fresh_checkout_of_its_base() {
    let fixture = Fixture::new();
    fixture.case("x", "HEAD", "task");
    let case = fixture.loaded().remove(0);
    let task = |patch: &str| TaskOutcome {
        patch: Some(patch.to_string()),
        ..TaskOutcome::default()
    };
    let passed = score(&case, &fixture.repo(), &ReadsTree, &task(PATCH));
    assert_eq!(passed.verdict, Verdict::Pass);
    assert_eq!(passed.log, "out\nerr\n");
    assert!(passed.seconds.is_some());

    let wrong = PATCH.replace("+new", "+other");
    let failed = score(&case, &fixture.repo(), &ReadsTree, &task(&wrong));
    assert_eq!(failed.verdict, Verdict::Fail);

    let stale = PATCH.replace("-old", "-gone");
    let unapplied = score(&case, &fixture.repo(), &ReadsTree, &task(&stale));
    assert_eq!(unapplied.verdict, Verdict::Fail);
    assert!(
        unapplied.log.contains("does not apply"),
        "{}",
        unapplied.log
    );

    let empty = score(&case, &fixture.repo(), &ReadsTree, &task(""));
    assert_eq!(empty.verdict, Verdict::Fail);

    let broken = score(&case, &fixture.repo(), &Broken, &task(PATCH));
    assert_eq!(broken.verdict, Verdict::Error);
    assert_eq!(broken.reason.as_deref(), Some("no container"));

    let gone = fixture.root.path().join("gone");
    let uncloned = score(&case, &gone, &ReadsTree, &task(PATCH));
    assert_eq!(uncloned.verdict, Verdict::Error);
    assert_eq!(
        io_failure(std::io::Error::other("disk full")),
        (Verdict::Error, "disk full".to_string())
    );
    assert_eq!(
        std::fs::read_to_string(fixture.repo().join("file.txt")).unwrap(),
        "old\n"
    );
}

#[tokio::test]
async fn a_run_records_every_attempt_and_keeps_its_artifacts() {
    let fixture = Fixture::new();
    fixture.case("x", "HEAD", "task");
    let cases = fixture.loaded();
    let settings = fixture.settings(3);
    let delegate = Scripted(Mutex::new(vec![
        Ok(completed(
            json!({ "changes_patch": PATCH, "iterations": 2, "model_used": "ran" }),
        )),
        Err("spawn refused".to_string()),
        Ok(completed(json!({ "changes_patch": "" }))),
    ]));
    let mut progress = Vec::new();
    let records = run(&settings, &cases, &delegate, &ReadsTree, &mut progress)
        .await
        .unwrap();
    assert_eq!(records[0].verdict, Verdict::Pass);
    assert_eq!(records[0].iterations, Some(2));
    assert_eq!(records[0].tokens, None);
    assert_eq!(records[0].model, "ran");
    assert_eq!(records[1].model, "m");
    assert_eq!(records[1].verdict, Verdict::Error);
    assert_eq!(records[1].reason.as_deref(), Some("spawn refused"));
    assert_eq!(records[1].check_seconds, None);
    assert_eq!(load_results(&settings.out).unwrap(), records);
    assert_eq!(records[2].verdict, Verdict::Fail);
    for file in ["x.1.json", "x.1.patch", "x.1.log", "x.2.log"] {
        assert!(settings.out.join(file).is_file(), "{file}");
    }
    assert!(!settings.out.join("x.2.json").exists());
    let progress = String::from_utf8(progress).unwrap();
    assert!(progress.contains("x\t1\tpass\t0s"), "{progress}");
    assert!(progress.contains("x\t2\terror"), "{progress}");
    assert!(progress.contains("x\t3\tfail"), "{progress}");
    assert!(progress.contains("passed 1, failed 1, errors 1"));

    let again = run(&settings, &cases, &delegate, &ReadsTree, &mut Vec::new()).await;
    assert!(matches!(again, Err(ReplayError::ResultsExist(_))));
    let none = run(
        &fixture.settings(0),
        &cases,
        &delegate,
        &ReadsTree,
        &mut Vec::new(),
    )
    .await;
    assert!(matches!(none, Err(ReplayError::NoRepeats)));
}

#[derive(Default)]
struct FakeRuntime {
    calls: Mutex<Vec<Vec<String>>>,
    failing: &'static [&'static str],
    missing: bool,
}

impl CommandRunner for FakeRuntime {
    fn run(&self, _program: &str, args: &[String]) -> std::io::Result<RunOutput> {
        self.calls.lock().unwrap().push(args.to_vec());
        if self.missing {
            return Err(std::io::Error::other("not found"));
        }
        Ok(RunOutput {
            success: !self.failing.contains(&args[0].as_str()),
            stdout: String::new(),
            stderr: "boom\n".to_string(),
        })
    }
}

struct Exits;

impl CheckRunner for Exits {
    fn run(&self, command: &str, _timeout: Duration) -> Result<RawRun, String> {
        assert_eq!(command, "/nanna-check/check");
        Ok(raw(Some(0), false))
    }
}

fn exits(_handle: &ContainerHandle) -> Box<dyn CheckRunner> {
    Box::new(Exits)
}

fn checks(
    runtime: ContainerRuntime,
    fake: &Arc<FakeRuntime>,
) -> Result<ContainerChecks, ReplayError> {
    ContainerChecks::new(
        runtime,
        "img",
        Duration::from_secs(5),
        Arc::clone(fake) as Arc<dyn CommandRunner>,
        exits,
    )
}

#[test]
fn checks_need_a_runtime_and_a_local_image() {
    let fake = Arc::new(FakeRuntime::default());
    assert!(matches!(
        checks(ContainerRuntime::None, &fake),
        Err(ReplayError::NoRuntime)
    ));
    for fake in [
        FakeRuntime {
            failing: &["image"],
            ..FakeRuntime::default()
        },
        FakeRuntime {
            missing: true,
            ..FakeRuntime::default()
        },
    ] {
        assert!(matches!(
            checks(ContainerRuntime::Podman, &Arc::new(fake)),
            Err(ReplayError::MissingImage(_))
        ));
    }
}

#[test]
fn a_check_runs_in_a_networkless_container_that_is_removed() {
    let tree = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeRuntime::default());
    let run = checks(ContainerRuntime::Podman, &fake)
        .unwrap()
        .check(tree.path(), Path::new("/c"))
        .unwrap();
    assert_eq!(run.exit_code, Some(0));
    let calls = fake.calls.lock().unwrap();
    let start = &calls[1];
    for expected in [
        "--network=none",
        "--pull=never",
        "--entrypoint=sleep",
        "--stop-timeout=0",
        "--userns=keep-id",
        "--rm",
        "-v=/c:/nanna-check:ro,Z",
    ] {
        assert!(start.iter().any(|a| a == expected), "{expected}: {start:?}");
    }
    assert!(start.iter().all(|a| !a.starts_with("-p")), "{start:?}");
    assert_eq!(start[start.len() - 2..], ["img", "65"]);
    assert_eq!(calls[2][..2], ["rm", "-f"]);
}

#[test]
fn docker_checks_run_as_the_owner_of_the_tree() {
    let tree = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeRuntime::default());
    checks(ContainerRuntime::Docker, &fake)
        .unwrap()
        .check(tree.path(), tree.path())
        .unwrap();
    let calls = fake.calls.lock().unwrap();
    let names_owner = calls[1].iter().any(|a| a.starts_with("--user="));
    assert_eq!(names_owner, cfg!(unix), "{:?}", calls[1]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(tree.path()).unwrap();
        let owner = format!("--user={}:{}", meta.uid(), meta.gid());
        assert!(calls[1].contains(&owner), "{:?}", calls[1]);
    }
}

#[test]
fn a_container_that_will_not_start_is_an_error_and_is_still_removed() {
    let fake = Arc::new(FakeRuntime {
        failing: &["run", "rm"],
        ..FakeRuntime::default()
    });
    let error = checks(ContainerRuntime::Podman, &fake)
        .unwrap()
        .check(Path::new("/t"), Path::new("/c"))
        .unwrap_err();
    assert_eq!(error, "podman run: boom");
    assert_eq!(fake.calls.lock().unwrap().len(), 3);
}

#[test]
fn the_check_is_executed_inside_the_named_container() {
    let handle = ContainerHandle {
        name: "c".to_string(),
        runtime: ContainerRuntime::None,
        port: None,
        needs_cleanup: false,
    };
    let runner = exec_in_work_dir(&handle);
    assert!(runner.run("true", Duration::from_secs(1)).is_err());
}

fn record(case: &str, verdict: Verdict, seconds: f64, tokens: Option<u64>) -> Record {
    Record {
        case: case.to_string(),
        run: 1,
        verdict,
        reason: None,
        seconds,
        check_seconds: None,
        iterations: tokens.map(|n| n / 10),
        tokens,
        identity: "i".to_string(),
        model: "m".to_string(),
        audit_model: "a".to_string(),
        image: "img".to_string(),
        base: "b".to_string(),
        case_digest: "d".to_string(),
    }
}

#[test]
fn comparing_two_sets_totals_only_the_cases_they_share_unchanged() {
    let baseline = [
        record("same", Verdict::Pass, 10.0, Some(100)),
        record("same", Verdict::Fail, 20.0, Some(200)),
        record("edited", Verdict::Pass, 1.0, None),
        record("old", Verdict::Pass, 1.0, None),
    ];
    let mut candidate = vec![
        record("same", Verdict::Pass, 5.0, Some(50)),
        record("same", Verdict::Pass, 7.0, None),
        record("same", Verdict::Error, 9.0, None),
        record("edited", Verdict::Fail, 2.0, None),
        record("new", Verdict::Pass, 2.0, None),
    ];
    candidate[3].case_digest = "e".to_string();
    for record in &mut candidate {
        record.model = "n".to_string();
    }
    let text = compare(&baseline, &candidate);
    assert!(text.contains("model: m -> n\n"), "{text}");
    assert!(text.contains("audit model: a\n"), "{text}");
    assert!(
        text.contains("same\t1/2 -> 2/3 (1 error)\t15 -> 7\t15 -> 5\t150 -> 50\n"),
        "{text}"
    );
    assert!(text.contains("total\t1/2 -> 2/3 (1 error)\t"), "{text}");
    assert!(text.contains("old\t1/1 -> -\t1 -> -\t- -> -"), "{text}");
    assert!(text.contains("edited: base, task or check changed"));
    assert!(text.contains("old: only in the baseline"));
    assert!(text.contains("new: only in the candidate"));
}

#[test]
fn a_result_set_that_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(load_results(dir.path()), Err(ReplayError::Io(..))));
    std::fs::write(dir.path().join(RESULTS_FILE), "{}\n").unwrap();
    assert!(load_results(dir.path())
        .unwrap_err()
        .to_string()
        .contains(":1:"));
}

#[test]
fn only_a_card_confined_to_its_workspace_may_be_evaluated() {
    let dir = tempfile::tempdir().unwrap();
    crate::identity::init_catalog(dir.path(), None, "gemma4:e4b").unwrap();
    let starter = std::fs::read_to_string(dir.path().join("implementer.toml")).unwrap();
    let wider = starter.replace("\"workspace\"", "\"repository\"");
    std::fs::write(
        dir.path().join("publisher.toml"),
        wider.replace("\"implementer\"", "\"publisher\""),
    )
    .unwrap();
    let repo = tempfile::tempdir().unwrap();
    let load = || IdentityCatalog::load(dir.path()).unwrap();
    let model_of = |name: &str| card_model(load(), repo.path(), name);
    assert_eq!(model_of("implementer").unwrap(), "gemma4:e4b");
    assert!(matches!(
        model_of("publisher"),
        Err(ReplayError::CardActsOutsideWorkspace(_))
    ));
    assert!(matches!(
        model_of("nobody"),
        Err(ReplayError::UnknownIdentity(_))
    ));
    let local = repo.path().join(".nanna/agents");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(
        local.join("implementer.toml"),
        starter.replace("gemma4:e4b", "repo-model"),
    )
    .unwrap();
    assert_eq!(model_of("implementer").unwrap(), "repo-model");
    std::fs::write(local.join("implementer.toml"), wider).unwrap();
    assert!(matches!(
        model_of("implementer"),
        Err(ReplayError::RepoCard(_))
    ));
}
