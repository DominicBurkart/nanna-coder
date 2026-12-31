use crate::container::{ContainerConfig, ContainerHandle, ContainerRuntime, NetworkPolicy};
use crate::effects::EffectClass;
use crate::identity::{IdentityCatalog, IdentityError};
use crate::sidecar::CommandRunner;
use crate::verify::{CheckRunner, ProcessCheckRunner, RawRun};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;

pub const RESULTS_FILE: &str = "results.jsonl";
const WORK_DIR: &str = "/work";
const CHECK_DIR: &str = "/nanna-check";
const TEARDOWN_SLACK: Duration = Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum ReplayError {
    #[error("{0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("the repository's identity cards are unusable: {0}")]
    RepoCard(#[from] IdentityError),
    #[error("the catalog has no identity `{0}`")]
    UnknownIdentity(String),
    #[error("identity `{0}` may act beyond its workspace; an eval repeats every task, so give it a card with max_effect = \"workspace\"")]
    CardActsOutsideWorkspace(String),
    #[error("{0} holds no case directories")]
    NoCases(PathBuf),
    #[error("case {case}: `{base}` is not a commit in {repo}")]
    UnknownBase {
        case: String,
        base: String,
        repo: PathBuf,
    },
    #[error("case {0}: the task is empty")]
    EmptyTask(String),
    #[error("--repeat must be at least 1")]
    NoRepeats,
    #[error("no container runtime: install podman and run a nanna built from source; checks never run on the host")]
    NoRuntime,
    #[error("image {0} is not available locally; pull or build it first")]
    MissingImage(String),
    #[error("{0} already holds results; give each run its own --out directory")]
    ResultsExist(PathBuf),
    #[error("{0}:{1}: not a result record: {2}")]
    BadRecord(PathBuf, usize, serde_json::Error),
}

fn at<T>(path: &Path, result: std::io::Result<T>) -> Result<T, ReplayError> {
    result.map_err(|e| ReplayError::Io(path.to_path_buf(), e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Case {
    pub name: String,
    pub base: String,
    pub task: String,
    pub check: Vec<u8>,
    pub digest: String,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.autocrlf=false", "-c", "core.eol=lf"])
        .args(args)
        .current_dir(dir);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    let out = command
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn digest(base: &str, task: &str, check: &[u8]) -> String {
    let mut hash = Sha256::new();
    for part in [base.as_bytes(), task.as_bytes(), check] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

pub fn card_model(
    catalog: IdentityCatalog,
    repo: &Path,
    identity: &str,
) -> Result<String, ReplayError> {
    let catalog = catalog.with_repo_overrides(repo)?;
    let card = catalog
        .get(identity)
        .ok_or_else(|| ReplayError::UnknownIdentity(identity.to_string()))?;
    if card.scope.max_effect > EffectClass::Workspace {
        return Err(ReplayError::CardActsOutsideWorkspace(identity.to_string()));
    }
    Ok(card.identity.model.clone())
}

pub fn load_cases(dir: &Path, repo: &Path) -> Result<Vec<Case>, ReplayError> {
    let mut paths = Vec::new();
    for entry in at(dir, std::fs::read_dir(dir))? {
        let path = at(dir, entry)?.path();
        if path.is_dir() {
            paths.push(path);
        }
    }
    paths.sort();
    if paths.is_empty() {
        return Err(ReplayError::NoCases(dir.to_path_buf()));
    }
    paths.iter().map(|path| load_case(path, repo)).collect()
}

fn load_case(path: &Path, repo: &Path) -> Result<Case, ReplayError> {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let text = |file: &str| {
        let file = path.join(file);
        at(&file, std::fs::read_to_string(&file)).map(|text| text.trim().to_string())
    };
    let named = text("base")?;
    let task = text("task")?;
    let check_path = path.join("check");
    let check = at(&check_path, std::fs::read(&check_path))?;
    if task.is_empty() {
        return Err(ReplayError::EmptyTask(name));
    }
    let commit = format!("{named}^{{commit}}");
    let base = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ],
    )
    .map_err(|_| ReplayError::UnknownBase {
        case: name.clone(),
        base: named.clone(),
        repo: repo.to_path_buf(),
    })?;
    let digest = digest(&base, &task, &check);
    Ok(Case {
        name,
        base,
        task,
        check,
        digest,
    })
}

#[async_trait(?Send)]
pub trait Delegate {
    async fn delegate(&self, task: &str, repo: &Path, base: &str) -> Result<Value, String>;
}

pub trait Checks {
    fn check(&self, tree: &Path, check_dir: &Path) -> Result<RawRun, String>;
}

pub type Attach = fn(&ContainerHandle) -> Box<dyn CheckRunner>;

pub fn exec_in_work_dir(handle: &ContainerHandle) -> Box<dyn CheckRunner> {
    Box::new(ProcessCheckRunner::for_container(handle, WORK_DIR))
}

pub struct ContainerChecks {
    runtime: ContainerRuntime,
    image: String,
    timeout: Duration,
    commands: Arc<dyn CommandRunner>,
    attach: Attach,
}

impl ContainerChecks {
    pub fn new(
        runtime: ContainerRuntime,
        image: &str,
        timeout: Duration,
        commands: Arc<dyn CommandRunner>,
        attach: Attach,
    ) -> Result<Self, ReplayError> {
        if !runtime.is_available() {
            return Err(ReplayError::NoRuntime);
        }
        let checks = Self {
            runtime,
            image: image.to_string(),
            timeout,
            commands,
            attach,
        };
        checks
            .runtime_command(&["image", "inspect", image].map(String::from))
            .map_err(|_| ReplayError::MissingImage(image.to_string()))?;
        Ok(checks)
    }

    fn runtime_command(&self, args: &[String]) -> Result<(), String> {
        let program = self.runtime.command();
        let out = self
            .commands
            .run(program, args)
            .map_err(|e| format!("cannot run {program}: {e}"))?;
        if out.success {
            Ok(())
        } else {
            Err(format!("{program} {}: {}", args[0], out.stderr.trim()))
        }
    }

    fn start_args(&self, name: &str, tree: &Path, check_dir: &Path) -> Vec<String> {
        let mut additional = vec![
            "--pull=never".to_string(),
            "--entrypoint=sleep".to_string(),
            "--stop-timeout=0".to_string(),
            format!("-v={}:{WORK_DIR}:Z", tree.display()),
            format!("-v={}:{CHECK_DIR}:ro,Z", check_dir.display()),
        ];
        #[cfg(unix)]
        if self.runtime == ContainerRuntime::Docker {
            use std::os::unix::fs::MetadataExt;
            if let Ok(meta) = std::fs::metadata(tree) {
                additional.push(format!("--user={}:{}", meta.uid(), meta.gid()));
            }
        }
        let config = ContainerConfig {
            container_name: name.to_string(),
            port_mapping: None,
            network: NetworkPolicy::Disabled,
            additional_args: additional,
            ..ContainerConfig::default()
        };
        let mut args = vec!["run".to_string()];
        args.extend(config.run_args(&self.runtime, &self.image));
        args.push((self.timeout + TEARDOWN_SLACK).as_secs().to_string());
        args
    }
}

impl Checks for ContainerChecks {
    fn check(&self, tree: &Path, check_dir: &Path) -> Result<RawRun, String> {
        let name = format!("nanna-eval-{}", uuid::Uuid::new_v4().simple());
        let handle = ContainerHandle {
            name: name.clone(),
            runtime: self.runtime.clone(),
            port: None,
            needs_cleanup: false,
        };
        let run = self
            .runtime_command(&self.start_args(&name, tree, check_dir))
            .and_then(|()| (self.attach)(&handle).run(&format!("{CHECK_DIR}/check"), self.timeout));
        if let Err(error) = self.runtime_command(&["rm", "-f", &name].map(String::from)) {
            tracing::warn!("{error}");
        }
        run
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Error,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
            Verdict::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub case: String,
    pub run: usize,
    pub verdict: Verdict,
    pub reason: Option<String>,
    pub seconds: f64,
    pub check_seconds: Option<f64>,
    pub iterations: Option<u64>,
    pub tokens: Option<u64>,
    pub identity: String,
    pub model: String,
    pub audit_model: String,
    pub image: String,
    pub base: String,
    pub case_digest: String,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub repo: PathBuf,
    pub out: PathBuf,
    pub repeat: usize,
    pub identity: String,
    pub model: String,
    pub audit_model: String,
    pub image: String,
}

#[derive(Debug, Default, PartialEq)]
struct TaskOutcome {
    patch: Option<String>,
    failure: Option<String>,
    iterations: Option<u64>,
    tokens: Option<u64>,
    model: Option<String>,
}

fn outcome(result: Result<Value, String>) -> TaskOutcome {
    let failed = |reason: String| TaskOutcome {
        failure: Some(reason),
        ..TaskOutcome::default()
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => return failed(error),
    };
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if result["isError"].as_bool() == Some(true) {
        let detail = &result["structuredContent"];
        return TaskOutcome {
            iterations: detail["diagnostics"]["iterations_completed"]
                .as_u64()
                .or_else(|| detail["iterations_completed"].as_u64()),
            tokens: detail["token_usage"]["total_tokens"].as_u64(),
            ..failed(format!(
                "the task failed: {}",
                text.lines().next().unwrap_or_default()
            ))
        };
    }
    match serde_json::from_str::<Value>(text) {
        Ok(report) => TaskOutcome {
            patch: report["changes_patch"].as_str().map(String::from),
            failure: None,
            iterations: report["iterations"].as_u64(),
            tokens: report["token_usage"]["total_tokens"].as_u64(),
            model: report["model_used"].as_str().map(String::from),
        },
        Err(error) => failed(format!("the task result is not a report: {error}")),
    }
}

fn judge(run: &RawRun) -> (Verdict, Option<String>) {
    if run.timed_out {
        return (Verdict::Fail, Some("the check timed out".to_string()));
    }
    match run.exit_code {
        Some(0) => (Verdict::Pass, None),
        Some(code @ 125..=127) => (
            Verdict::Error,
            Some(format!("the check could not run: exit {code}")),
        ),
        Some(code) => (Verdict::Fail, Some(format!("the check exited {code}"))),
        None => (
            Verdict::Error,
            Some("the check was killed by a signal".to_string()),
        ),
    }
}

fn io_failure(error: std::io::Error) -> (Verdict, String) {
    (Verdict::Error, error.to_string())
}

fn prepare(case: &Case, repo: &Path, root: &Path, patch: &str) -> Result<(), (Verdict, String)> {
    let infra = |error: String| (Verdict::Error, error);
    let tree = root.join("tree");
    let check_dir = root.join("check");
    std::fs::create_dir(&check_dir).map_err(io_failure)?;
    let check = check_dir.join("check");
    std::fs::write(&check, &case.check).map_err(io_failure)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&check, std::fs::Permissions::from_mode(0o755))
            .map_err(io_failure)?;
    }
    let source = repo.to_string_lossy();
    let target = tree.to_string_lossy();
    git(
        root,
        &[
            "clone",
            "--quiet",
            "--no-hardlinks",
            "--no-checkout",
            "--",
            &source,
            &target,
        ],
    )
    .map_err(infra)?;
    git(&tree, &["checkout", "--quiet", "--detach", &case.base]).map_err(infra)?;
    let patch_file = root.join("task.patch");
    std::fs::write(&patch_file, patch).map_err(io_failure)?;
    git(
        &tree,
        &[
            "apply",
            "--whitespace=nowarn",
            &patch_file.to_string_lossy(),
        ],
    )
    .map_err(|error| (Verdict::Fail, format!("the patch does not apply: {error}")))?;
    Ok(())
}

struct Checked {
    verdict: Verdict,
    reason: Option<String>,
    log: String,
    seconds: Option<f64>,
}

impl Checked {
    fn without_check(verdict: Verdict, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            verdict,
            log: format!("{reason}\n"),
            reason: Some(reason),
            seconds: None,
        }
    }
}

fn score(case: &Case, repo: &Path, checks: &dyn Checks, task: &TaskOutcome) -> Checked {
    if let Some(failure) = &task.failure {
        return Checked::without_check(Verdict::Error, failure.clone());
    }
    let Some(patch) = task.patch.as_deref().filter(|patch| !patch.is_empty()) else {
        return Checked::without_check(Verdict::Fail, "the task changed no file");
    };
    let root = tempfile::tempdir()
        .map_err(io_failure)
        .and_then(|root| prepare(case, repo, root.path(), patch).map(|()| root));
    let root = match root {
        Ok(root) => root,
        Err((verdict, reason)) => return Checked::without_check(verdict, reason),
    };
    let started = Instant::now();
    match checks.check(&root.path().join("tree"), &root.path().join("check")) {
        Ok(run) => {
            let (verdict, reason) = judge(&run);
            Checked {
                verdict,
                reason,
                log: format!("{}{}", run.stdout, run.stderr),
                seconds: Some(started.elapsed().as_secs_f64()),
            }
        }
        Err(error) => Checked::without_check(Verdict::Error, error),
    }
}

fn save(path: &Path, contents: &str) -> Result<(), ReplayError> {
    at(path, std::fs::write(path, contents))
}

pub async fn run(
    settings: &Settings,
    cases: &[Case],
    delegate: &dyn Delegate,
    checks: &dyn Checks,
    progress: &mut dyn Write,
) -> Result<Vec<Record>, ReplayError> {
    if settings.repeat == 0 {
        return Err(ReplayError::NoRepeats);
    }
    let results = settings.out.join(RESULTS_FILE);
    if results.exists() {
        return Err(ReplayError::ResultsExist(settings.out.clone()));
    }
    at(&settings.out, std::fs::create_dir_all(&settings.out))?;
    let mut file = at(&results, std::fs::File::create_new(&results))?;
    let mut records = Vec::new();
    for attempt in 1..=settings.repeat {
        for case in cases {
            let started = Instant::now();
            let result = delegate
                .delegate(&case.task, &settings.repo, &case.base)
                .await;
            let seconds = started.elapsed().as_secs_f64();
            let stem = settings.out.join(format!("{}.{attempt}", case.name));
            let named = |extension: &str| {
                let mut path = stem.clone().into_os_string();
                path.push(extension);
                PathBuf::from(path)
            };
            if let Ok(value) = &result {
                save(&named(".json"), &format!("{value:#}\n"))?;
            }
            let task = outcome(result);
            if let Some(patch) = &task.patch {
                save(&named(".patch"), patch)?;
            }
            let checked = score(case, &settings.repo, checks, &task);
            save(&named(".log"), &checked.log)?;
            let record = Record {
                case: case.name.clone(),
                run: attempt,
                verdict: checked.verdict,
                reason: checked.reason,
                seconds,
                check_seconds: checked.seconds,
                iterations: task.iterations,
                tokens: task.tokens,
                identity: settings.identity.clone(),
                model: task.model.unwrap_or_else(|| settings.model.clone()),
                audit_model: settings.audit_model.clone(),
                image: settings.image.clone(),
                base: case.base.clone(),
                case_digest: case.digest.clone(),
            };
            let line = format!("{}\n", serde_json::json!(record));
            at(&results, file.write_all(line.as_bytes()))?;
            at(
                &results,
                writeln!(
                    progress,
                    "{}\t{attempt}\t{}\t{:.0}s",
                    record.case,
                    record.verdict.as_str(),
                    record.seconds
                ),
            )?;
            records.push(record);
        }
    }
    at(
        &results,
        writeln!(progress, "{}", tally(records.iter()).describe()),
    )?;
    Ok(records)
}

#[derive(Debug, Default)]
struct Tally {
    passed: usize,
    failed: usize,
    errors: usize,
    seconds: Vec<f64>,
    iterations: Vec<f64>,
    tokens: Vec<f64>,
}

fn median(values: &[f64]) -> String {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    match sorted.len() {
        0 => "-".to_string(),
        n if n % 2 == 1 => format!("{:.0}", sorted[middle]),
        _ => format!("{:.0}", (sorted[middle - 1] + sorted[middle]) / 2.0),
    }
}

impl Tally {
    fn passes(&self) -> String {
        let total = self.passed + self.failed + self.errors;
        if total == 0 {
            return "-".to_string();
        }
        let mut text = format!("{}/{total}", self.passed);
        if self.errors > 0 {
            let _ = write!(text, " ({} error)", self.errors);
        }
        text
    }

    fn describe(&self) -> String {
        format!(
            "passed {}, failed {}, errors {}",
            self.passed, self.failed, self.errors
        )
    }

    fn cells(&self) -> [String; 4] {
        [
            self.passes(),
            median(&self.seconds),
            median(&self.iterations),
            median(&self.tokens),
        ]
    }
}

fn tally<'a>(records: impl Iterator<Item = &'a Record>) -> Tally {
    records.fold(Tally::default(), |mut tally, record| {
        match record.verdict {
            Verdict::Pass => tally.passed += 1,
            Verdict::Fail => tally.failed += 1,
            Verdict::Error => tally.errors += 1,
        }
        tally.seconds.push(record.seconds);
        tally.iterations.extend(record.iterations.map(|n| n as f64));
        tally.tokens.extend(record.tokens.map(|n| n as f64));
        tally
    })
}

pub fn load_results(dir: &Path) -> Result<Vec<Record>, ReplayError> {
    let path = dir.join(RESULTS_FILE);
    at(&path, std::fs::read_to_string(&path))?
        .lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line)
                .map_err(|e| ReplayError::BadRecord(path.clone(), index + 1, e))
        })
        .collect()
}

fn by_case(records: &[Record]) -> BTreeMap<&str, Vec<&Record>> {
    let mut cases: BTreeMap<&str, Vec<&Record>> = BTreeMap::new();
    for record in records {
        cases.entry(&record.case).or_default().push(record);
    }
    cases
}

type Field = fn(&Record) -> &str;

fn distinct(records: &[Record], field: Field) -> String {
    let values: BTreeSet<&str> = records.iter().map(field).collect();
    values.into_iter().collect::<Vec<_>>().join(", ")
}

pub fn compare(baseline: &[Record], candidate: &[Record]) -> String {
    let mut out = String::new();
    let settings: [(&str, Field); 4] = [
        ("identity", |r| &r.identity),
        ("model", |r| &r.model),
        ("audit model", |r| &r.audit_model),
        ("image", |r| &r.image),
    ];
    for (name, field) in settings {
        let (before, after) = (distinct(baseline, field), distinct(candidate, field));
        let change = if before == after {
            before
        } else {
            format!("{before} -> {after}")
        };
        let _ = writeln!(out, "{name}: {change}");
    }
    let _ = writeln!(
        out,
        "\ncase\tpassed\tseconds\titerations\ttokens\t(baseline -> candidate, medians)"
    );
    let (before, after) = (by_case(baseline), by_case(candidate));
    let names: BTreeSet<&str> = before.keys().chain(after.keys()).copied().collect();
    let mut shared = BTreeSet::new();
    let mut notes = String::new();
    for name in names {
        let side = |cases: &BTreeMap<&str, Vec<&Record>>| {
            tally(cases.get(name).into_iter().flatten().copied())
        };
        let digests = |cases: &BTreeMap<&str, Vec<&Record>>| -> BTreeSet<String> {
            cases
                .get(name)
                .into_iter()
                .flatten()
                .map(|r| r.case_digest.clone())
                .collect()
        };
        match (before.contains_key(name), after.contains_key(name)) {
            (true, true) if digests(&before) == digests(&after) => {
                shared.insert(name);
            }
            (true, true) => {
                let _ = writeln!(
                    notes,
                    "{name}: base, task or check changed; left out of the total"
                );
            }
            (true, false) => {
                let _ = writeln!(notes, "{name}: only in the baseline; left out of the total");
            }
            _ => {
                let _ = writeln!(
                    notes,
                    "{name}: only in the candidate; left out of the total"
                );
            }
        }
        row(&mut out, name, &side(&before), &side(&after));
    }
    let total =
        |records: &[Record]| tally(records.iter().filter(|r| shared.contains(r.case.as_str())));
    row(&mut out, "total", &total(baseline), &total(candidate));
    out.push_str(&notes);
    out
}

fn row(out: &mut String, name: &str, before: &Tally, after: &Tally) {
    let _ = write!(out, "{name}");
    for (before, after) in before.cells().iter().zip(after.cells()) {
        let _ = write!(out, "\t{before} -> {after}");
    }
    out.push('\n');
}

#[cfg(test)]
mod tests;
