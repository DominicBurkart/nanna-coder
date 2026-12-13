use super::{TaskId, TaskManager, TaskStatus};
use crate::scheduler::{LaunchTarget, QueuedTask};
use crate::telemetry::JsonlExporter;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use model::provider::{ModelProvider, ModelResult};
use model::types::{ChatRequest, ChatResponse, ModelInfo};
use serde::Serialize;
use serde_json::Value;
use sha2::Sha256;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

const PATH_ENV: &str = "NANNA_DELEGATIONS_PATH";
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const SCHEMA_VERSION: u32 = 1;
const KEY_FILE: &str = "delegations.key";
const KEY_BYTES: usize = 32;
const KEY_TEMP_PREFIX: &str = "delegations.tmp";
const KEY_TEMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_FINISHED_RUNS: usize = 1024;
const MAX_ID_CHARS: usize = 128;
const PARKED: [&str; 3] = [
    "RestoreAuditFailed",
    "RestoreAuditDeferred",
    "RestoreSessionRegistryFailed",
];

fn log_path_from(lookup: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |key| {
        lookup(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    set(PATH_ENV).or_else(|| {
        set("XDG_DATA_HOME")
            .filter(|dir| dir.is_absolute())
            .or_else(|| set("HOME").map(|home| home.join(".local/share")))
            .map(|data| data.join("nanna/delegations.jsonl"))
    })
}

pub(crate) fn process_log_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    log_path_from(&|key| std::env::var_os(key))
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Caller {
    episode_id: Option<String>,
    orchestrator_session_id: Option<String>,
    merge_base_sha: Option<String>,
    merge_ours_sha: Option<String>,
    merge_theirs_sha: Option<String>,
    shadow: Option<bool>,
}

pub(crate) struct CallerArguments<'a> {
    pub(crate) episode_id: Option<&'a Value>,
    pub(crate) orchestrator_session_id: Option<&'a Value>,
    pub(crate) merge_base_sha: Option<&'a Value>,
    pub(crate) merge_ours_sha: Option<&'a Value>,
    pub(crate) merge_theirs_sha: Option<&'a Value>,
    pub(crate) shadow: Option<&'a Value>,
}

impl CallerArguments<'_> {
    pub(crate) fn checked(self) -> Result<Caller, String> {
        Ok(Caller {
            episode_id: identifier("episode_id", self.episode_id)?,
            orchestrator_session_id: identifier(
                "orchestrator_session_id",
                self.orchestrator_session_id,
            )?,
            merge_base_sha: object_id("merge_base_sha", self.merge_base_sha)?,
            merge_ours_sha: object_id("merge_ours_sha", self.merge_ours_sha)?,
            merge_theirs_sha: object_id("merge_theirs_sha", self.merge_theirs_sha)?,
            shadow: match self.shadow {
                None | Some(Value::Null) => None,
                Some(Value::Bool(shadow)) => Some(*shadow),
                Some(_) => return Err("shadow must be a boolean".to_string()),
            },
        })
    }
}

fn text(
    name: &str,
    value: Option<&Value>,
    accepts: impl Fn(&str) -> bool,
    expected: &str,
) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if accepts(text) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{name} must be {expected}")),
    }
}

fn identifier(name: &str, value: Option<&Value>) -> Result<Option<String>, String> {
    let accepts = |text: &str| {
        (1..=MAX_ID_CHARS).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    };
    text(
        name,
        value,
        accepts,
        "1 to 128 characters from A-Z, a-z, 0-9, '.', '_', ':' and '-'",
    )
}

fn object_id(name: &str, value: Option<&Value>) -> Result<Option<String>, String> {
    let accepts =
        |text: &str| (7..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit());
    text(name, value, accepts, "7 to 64 hexadecimal characters")
}

tokio::task_local! {
    static CALLER: Caller;
}

pub(crate) async fn with_caller<F: std::future::Future>(caller: Caller, work: F) -> F::Output {
    CALLER.scope(caller, work).await
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(crate) struct TokenTotals {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    model_calls: u64,
    metered_calls: u64,
}

#[derive(Default)]
struct Meter(Mutex<TokenTotals>);

impl Meter {
    fn totals(&self) -> Option<TokenTotals> {
        Some(*locked(&self.0)).filter(|totals| totals.metered_calls > 0)
    }
}

struct MeteredProvider {
    inner: Arc<dyn ModelProvider>,
    meter: Arc<Meter>,
}

fn metered(inner: Arc<dyn ModelProvider>, meter: Arc<Meter>) -> Arc<dyn ModelProvider> {
    Arc::new(MeteredProvider { inner, meter })
}

#[async_trait]
impl ModelProvider for MeteredProvider {
    async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
        locked(&self.meter.0).model_calls += 1;
        let response = self.inner.chat(request).await?;
        if let Some(usage) = &response.usage {
            let mut totals = locked(&self.meter.0);
            totals.prompt_tokens += u64::from(usage.prompt_tokens);
            totals.completion_tokens += u64::from(usage.completion_tokens);
            totals.total_tokens += u64::from(usage.total_tokens);
            totals.metered_calls += 1;
        }
        Ok(response)
    }

    async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
        self.inner.list_models().await
    }

    async fn health_check(&self) -> ModelResult<()> {
        self.inner.health_check().await
    }

    fn provider_name(&self) -> &'static str {
        self.inner.provider_name()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RunMetrics {
    token_usage: Option<TokenTotals>,
    wall_time_ms: Option<u64>,
    terminal_reason: String,
}

impl RunMetrics {
    pub(crate) fn annotate(&self, target: &mut serde_json::Value) {
        let fields = serde_json::to_value(self).unwrap_or_default();
        if let (Some(target), serde_json::Value::Object(fields)) = (target.as_object_mut(), fields)
        {
            target.extend(fields);
        }
    }
}

#[derive(Debug, Default, Serialize)]
struct Sizes {
    description_chars: usize,
    max_iterations: usize,
    iterations: usize,
    tool_calls: Option<usize>,
    files_modified: Option<usize>,
    patch_bytes: Option<usize>,
    result_summary_chars: Option<usize>,
}

#[derive(Serialize)]
struct Record {
    schema_version: u32,
    task_id: String,
    kind: LaunchTarget,
    identity: Option<String>,
    repo: Option<String>,
    #[serde(flatten)]
    caller: Caller,
    model: String,
    harness_revision: String,
    submitted_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    outcome: &'static str,
    #[serde(flatten)]
    metrics: RunMetrics,
    sizes: Sizes,
}

struct Run {
    queued: Option<QueuedTask>,
    caller: Caller,
    started: Option<Instant>,
    meter: Arc<Meter>,
    finished: Option<RunMetrics>,
}

#[derive(Default)]
pub(super) struct Ledger {
    runs: Mutex<HashMap<TaskId, Run>>,
    finished_order: Mutex<VecDeque<TaskId>>,
    log: Mutex<Option<PathBuf>>,
}

impl Ledger {
    fn log_to(&self, path: PathBuf) {
        *locked(&self.log) = Some(path);
    }

    pub(super) fn open(&self, queued: &QueuedTask) {
        let run = Run {
            queued: Some(queued.clone()),
            caller: CALLER.try_with(Clone::clone).unwrap_or_default(),
            started: None,
            meter: Arc::default(),
            finished: None,
        };
        locked(&self.runs).insert(queued.id.clone(), run);
    }

    pub(super) fn meter(
        &self,
        task_id: &TaskId,
        provider: Arc<dyn ModelProvider>,
    ) -> Arc<dyn ModelProvider> {
        match locked(&self.runs).get(task_id) {
            Some(run) => metered(provider, Arc::clone(&run.meter)),
            None => provider,
        }
    }

    fn metrics(&self, task_id: &TaskId) -> Option<RunMetrics> {
        locked(&self.runs).get(task_id)?.finished.clone()
    }

    pub(super) fn observe(&self, task_id: &TaskId, status: &TaskStatus) {
        self.settle(task_id, Some(status));
    }

    fn abandon(&self, task_id: &TaskId) {
        self.settle(task_id, None);
    }

    fn settle(&self, task_id: &TaskId, status: Option<&TaskStatus>) {
        let Some(record) = self.close(task_id, status) else {
            return;
        };
        let Some(path) = locked(&self.log).clone() else {
            return;
        };
        if let Err(error) = append(path, record) {
            tracing::warn!(task_id = %task_id, %error, "Could not record the delegated task");
        }
    }

    fn close(&self, task_id: &TaskId, status: Option<&TaskStatus>) -> Option<(Record, PathBuf)> {
        let mut runs = locked(&self.runs);
        let run = runs.get_mut(task_id)?;
        let mut sizes = Sizes::default();
        let (outcome, reason) = match status {
            None => ("failed", "RunAbandoned"),
            Some(TaskStatus::Pending) => return None,
            Some(TaskStatus::Running { .. }) => {
                run.started.get_or_insert_with(Instant::now);
                return None;
            }
            Some(TaskStatus::Completed { result, .. }) => {
                sizes.iterations = result.iterations;
                sizes.tool_calls = Some(result.tool_calls_made.len());
                sizes.files_modified = Some(result.files_modified.len());
                sizes.patch_bytes = Some(result.changes_patch.as_ref().map_or(0, String::len));
                sizes.result_summary_chars = Some(result.result_summary.chars().count());
                ("completed", "completed")
            }
            Some(TaskStatus::Failed { diagnostics, .. }) => {
                if PARKED.contains(&diagnostics.error_type.as_str()) {
                    return None;
                }
                sizes.iterations = diagnostics.iterations_completed;
                sizes.tool_calls = Some(diagnostics.tool_call_history.len());
                sizes.patch_bytes = diagnostics.partial_changes.as_ref().map(String::len);
                ("failed", diagnostics.error_type.as_str())
            }
            Some(TaskStatus::Cancelled {
                iterations_completed,
                ..
            }) => {
                sizes.iterations = *iterations_completed;
                ("cancelled", "cancelled")
            }
        };
        if run.finished.is_some() {
            return None;
        }
        let queued = run.queued.take()?;
        let metrics = RunMetrics {
            token_usage: run.meter.totals(),
            wall_time_ms: run
                .started
                .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            terminal_reason: reason.to_string(),
        };
        run.finished = Some(metrics.clone());
        sizes.description_chars = queued.description.chars().count();
        sizes.max_iterations = queued.max_iterations;
        let record = Record {
            schema_version: SCHEMA_VERSION,
            task_id: queued.id.0.clone(),
            kind: queued.launch,
            identity: queued.identity_hint.clone(),
            repo: None,
            caller: run.caller.clone(),
            model: queued.model.clone(),
            harness_revision: harness_revision(),
            submitted_at: queued.submitted_at,
            finished_at: Utc::now(),
            outcome,
            metrics,
            sizes,
        };
        let mut order = locked(&self.finished_order);
        order.push_back(task_id.clone());
        while order.len() > MAX_FINISHED_RUNS {
            if let Some(oldest) = order.pop_front() {
                runs.remove(&oldest);
            }
        }
        Some((record, queued.repo_path))
    }
}

pub(super) struct RunGuard {
    runner: Arc<super::TaskRunner>,
    id: TaskId,
}

impl RunGuard {
    pub(super) fn new(runner: Arc<super::TaskRunner>, id: TaskId) -> Self {
        Self { runner, id }
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.runner.delegations.abandon(&self.id);
        }
    }
}

fn append(log: PathBuf, (mut record, repo): (Record, PathBuf)) -> Result<(), String> {
    record.repo = local_key(&log).map(|key| repo_key(&key, &repo));
    let line = serde_json::to_string(&record).map_err(|e| e.to_string())?;
    JsonlExporter::new(log, MAX_LOG_BYTES)
        .append(vec![line])
        .map_err(|e| e.to_string())
}

fn revision_label(version: &str, revision: Option<&str>) -> String {
    match revision.filter(|revision| !revision.is_empty()) {
        Some(revision) => format!("{version}+{revision}"),
        None => version.to_string(),
    }
}

fn harness_revision() -> String {
    revision_label(
        env!("CARGO_PKG_VERSION"),
        option_env!("NANNA_HARNESS_REVISION"),
    )
}

fn remove_stale_key_temporaries(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .file_name()
            .to_string_lossy()
            .starts_with(KEY_TEMP_PREFIX)
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= KEY_TEMP_MAX_AGE);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn publish_key(path: &Path) -> Option<()> {
    if let Some(dir) = path.parent() {
        remove_stale_key_temporaries(dir);
    }
    let tmp = path.with_file_name(format!("{KEY_TEMP_PREFIX}{}", rand::random::<u64>()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&tmp).and_then(|mut file| {
        file.write_all(&rand::random::<[u8; KEY_BYTES]>())?;
        file.sync_all()
    });
    if written.is_ok() && !path.exists() {
        let _ = std::fs::hard_link(&tmp, path);
    }
    let _ = std::fs::remove_file(&tmp);
    written.ok()
}

fn local_key(log: &Path) -> Option<[u8; KEY_BYTES]> {
    let path = log.with_file_name(KEY_FILE);
    crate::telemetry::create_private_dir(path.parent()?).ok()?;
    if std::fs::symlink_metadata(&path).is_err() {
        publish_key(&path)?;
    }
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    std::fs::read(&path).ok()?.try_into().ok()
}

fn keyed_hex(key: &[u8], bytes: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(bytes);
    mac.finalize()
        .into_bytes()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn repo_name(slug: Option<String>, path: &Path) -> Vec<u8> {
    match slug {
        Some(slug) => slug.to_ascii_lowercase().into_bytes(),
        None => std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .into_os_string()
            .into_encoded_bytes(),
    }
}

fn repo_key(key: &[u8], path: &Path) -> String {
    keyed_hex(key, &repo_name(crate::scope::origin_slug(path), path))
}

impl TaskManager {
    pub(crate) fn record_delegations(&self, path: Option<PathBuf>) {
        if let Some(path) = path {
            self.runner.delegations.log_to(path);
        }
    }

    pub(crate) fn run_metrics(&self, task_id: &TaskId) -> Option<RunMetrics> {
        self.runner.delegations.metrics(task_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auditor::test_support::{fixture_gate, repo_with_origin, shared_repo};
    use crate::mcp::handlers::{
        handle_assign_task, task_result_to_call_tool_result, task_result_with_metrics,
    };
    use crate::scheduler::QueuedTask;
    use crate::task::tests::{stop_response, MockProvider};
    use crate::task::FailureDiagnostics;
    use async_trait::async_trait;
    use chrono::Utc;
    use model::provider::ModelResult;
    use model::types::{ChatMessage, ChatRequest, ChatResponse, ModelInfo, Usage};
    use serde_json::json;
    use std::collections::{BTreeSet, HashMap};
    use std::ffi::OsString;
    use std::time::Duration;

    fn costing(content: &str, prompt: u32, completion: u32) -> ChatResponse {
        let mut response = stop_response(content);
        response.usage = Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
        });
        response
    }

    fn resolve(vars: &[(&str, &str)]) -> Option<PathBuf> {
        let vars: HashMap<&str, &str> = vars.iter().copied().collect();
        log_path_from(&|key| vars.get(key).map(OsString::from))
    }

    fn absolute(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    fn text_of(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn the_log_location_prefers_the_override_then_the_data_directory() {
        let (log, xdg, home) = (absolute("log.jsonl"), absolute("xdg"), absolute("home"));
        let all = [
            (PATH_ENV, text_of(&log)),
            ("XDG_DATA_HOME", text_of(&xdg)),
            ("HOME", text_of(&home)),
        ];
        assert_eq!(resolve(&all), Some(log.clone()));
        assert_eq!(
            resolve(&all[1..]),
            Some(xdg.join("nanna/delegations.jsonl"))
        );
        assert_eq!(
            resolve(&all[2..]),
            Some(home.join(".local/share").join("nanna/delegations.jsonl"))
        );
        assert_eq!(resolve(&[]), None);
    }

    #[test]
    fn empty_variables_and_a_relative_data_directory_are_ignored() {
        let home = absolute("home");
        assert_eq!(
            resolve(&[
                (PATH_ENV, ""),
                ("XDG_DATA_HOME", "relative"),
                ("HOME", text_of(&home))
            ]),
            Some(home.join(".local/share").join("nanna/delegations.jsonl"))
        );
        assert_eq!(resolve(&[("HOME", "")]), None);
    }

    #[test]
    fn unit_tests_never_resolve_the_real_log() {
        assert_eq!(process_log_path(), None);
    }

    #[tokio::test]
    async fn the_meter_sums_usage_and_counts_unmetered_calls() {
        let inner = MockProvider::new(vec![
            costing("a", 5, 7),
            stop_response("b"),
            costing("c", 11, 13),
        ]);
        let meter = Arc::new(Meter::default());
        let provider = metered(inner, Arc::clone(&meter));
        assert_eq!(meter.totals(), None);
        for _ in 0..4 {
            let _ = provider
                .chat(ChatRequest::new("m", vec![ChatMessage::user("hi")]))
                .await;
        }
        assert_eq!(
            meter.totals(),
            Some(TokenTotals {
                prompt_tokens: 16,
                completion_tokens: 20,
                total_tokens: 36,
                model_calls: 4,
                metered_calls: 2,
            })
        );
        assert_eq!(provider.provider_name(), "mock");
        assert!(provider.list_models().await.unwrap().is_empty());
        assert!(provider.health_check().await.is_ok());
    }

    #[tokio::test]
    async fn a_provider_that_reports_no_usage_yields_no_totals() {
        let meter = Arc::new(Meter::default());
        let provider = metered(
            MockProvider::new(vec![stop_response("a")]),
            Arc::clone(&meter),
        );
        provider
            .chat(ChatRequest::new("m", vec![ChatMessage::user("hi")]))
            .await
            .unwrap();
        assert_eq!(meter.totals(), None);
    }

    fn schema() -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../docs/schemas/delegation-record.v{SCHEMA_VERSION}.schema.json"
        ));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn has_type(value: &Value, name: &str) -> bool {
        match name {
            "object" => value.is_object(),
            "string" => value.is_string(),
            "integer" => value.is_u64() || value.is_i64(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            other => panic!("the schema check does not know the type {other}"),
        }
    }

    fn violations(rule: &Value, value: &Value, at: &str) -> Vec<String> {
        let mut found = Vec::new();
        for (keyword, expected) in rule.as_object().unwrap() {
            let holds = match keyword.as_str() {
                "$schema" | "title" | "description" => true,
                "type" => match expected.as_array() {
                    Some(names) => names.iter().any(|n| has_type(value, n.as_str().unwrap())),
                    None => has_type(value, expected.as_str().unwrap()),
                },
                "const" => value == expected,
                "enum" => expected.as_array().unwrap().contains(value),
                "minimum" => value
                    .as_i64()
                    .is_none_or(|n| n >= expected.as_i64().unwrap()),
                "pattern" => value.as_str().is_none_or(|text| {
                    regex::Regex::new(expected.as_str().unwrap())
                        .unwrap()
                        .is_match(text)
                }),
                "format" => {
                    assert_eq!(expected, "date-time");
                    value
                        .as_str()
                        .is_none_or(|text| DateTime::parse_from_rfc3339(text).is_ok())
                }
                "required" => value.as_object().is_none_or(|object| {
                    expected
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|key| object.contains_key(key.as_str().unwrap()))
                }),
                "additionalProperties" => {
                    assert_eq!(expected, false);
                    value.as_object().is_none_or(|object| {
                        object
                            .keys()
                            .all(|key| rule["properties"].get(key).is_some())
                    })
                }
                "properties" => {
                    for (key, inner) in expected.as_object().unwrap() {
                        if let Some(field) = value.get(key) {
                            found.extend(violations(inner, field, &format!("{at}.{key}")));
                        }
                    }
                    true
                }
                other => panic!("the schema check does not know the keyword {other}"),
            };
            if !holds {
                found.push(format!("{at}: {keyword}"));
            }
        }
        found
    }

    fn pinned_record(line: &str) -> Value {
        let record: Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            violations(&schema(), &record, "record"),
            Vec::<String>::new(),
            "{record}"
        );
        record
    }

    #[test]
    fn the_schema_requires_every_field_it_describes_and_allows_no_other() {
        let schema = schema();
        assert_eq!(
            schema["properties"]["schema_version"]["const"],
            SCHEMA_VERSION
        );
        let reserved: BTreeSet<&str> = ["audit_wall_ms", "release_wait_ms", "escalations"].into();
        let objects = [
            (&schema, reserved),
            (&schema["properties"]["token_usage"], BTreeSet::new()),
            (&schema["properties"]["sizes"], BTreeSet::new()),
        ];
        for (object, optional) in objects {
            let required: BTreeSet<&str> = object["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|key| key.as_str().unwrap())
                .collect();
            let described: BTreeSet<&str> = object["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert!(required.is_subset(&described));
            assert_eq!(&described - &required, optional);
            assert_eq!(object["additionalProperties"], false);
        }
    }

    #[tokio::test]
    async fn the_schema_check_rejects_a_record_that_drifts() {
        let logged = Logged::new(1);
        let provider = MockProvider::new(vec![costing("Plan", 4, 2)]);
        logged.run("t", 2, provider).await;
        let good = logged.records().remove(0);
        let drifted = |change: &dyn Fn(&mut Value)| {
            let mut record = good.clone();
            change(&mut record);
            violations(&schema(), &record, "record")
        };
        for reserved in ["audit_wall_ms", "release_wait_ms", "escalations"] {
            assert_eq!(good.get(reserved), None);
            assert_eq!(drifted(&|r| r[reserved] = json!(0)), Vec::<String>::new());
            assert_eq!(
                drifted(&|r| r[reserved] = json!(-1)),
                [format!("record.{reserved}: minimum")]
            );
        }
        assert_eq!(
            drifted(&|r| r["extra"] = json!(1)),
            ["record: additionalProperties"]
        );
        assert_eq!(
            drifted(&|r| {
                r.as_object_mut().unwrap().remove("repo");
            }),
            ["record: required"]
        );
        assert_eq!(
            drifted(&|r| r["schema_version"] = json!(2)),
            ["record.schema_version: const"]
        );
        assert_eq!(
            drifted(&|r| r["repo"] = json!("/a/path")),
            ["record.repo: pattern"]
        );
        assert_eq!(
            drifted(&|r| r["token_usage"]["total_tokens"] = json!("6")),
            ["record.token_usage.total_tokens: type"]
        );
        assert_eq!(
            drifted(&|r| r["finished_at"] = json!("yesterday")),
            ["record.finished_at: format"]
        );
    }

    #[test]
    fn a_librarian_record_fits_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let ledger = Ledger::default();
        ledger.log_to(path.clone());
        let mut queued = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
        queued.launch = serde_json::from_value(json!("librarian")).unwrap();
        ledger.open(&queued);
        ledger.observe(&queued.id, &failed("LibrarianUnavailable"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(pinned_record(text.trim())["kind"], "librarian");
    }

    struct Logged {
        manager: Arc<TaskManager>,
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl Logged {
        fn new(slots: usize) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("delegations.jsonl");
            let manager = Arc::new(TaskManager::new(slots));
            manager.record_delegations(Some(path.clone()));
            Self {
                manager,
                _dir: dir,
                path,
            }
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.path).unwrap_or_default()
        }

        fn records(&self) -> Vec<Value> {
            self.text().lines().map(pinned_record).collect()
        }

        async fn submit(
            &self,
            description: &str,
            max_iterations: usize,
            provider: Arc<dyn ModelProvider>,
        ) -> TaskId {
            self.manager
                .submit(
                    description.to_string(),
                    shared_repo().to_path_buf(),
                    "HEAD".to_string(),
                    "mock-model".to_string(),
                    max_iterations,
                    provider,
                )
                .await
        }

        async fn run(
            &self,
            description: &str,
            max_iterations: usize,
            provider: Arc<dyn ModelProvider>,
        ) -> (TaskId, TaskStatus) {
            let id = self.submit(description, max_iterations, provider).await;
            let status = self.manager.wait_terminal(&id).await.unwrap();
            (id, status)
        }
    }

    #[tokio::test]
    async fn a_completed_task_has_metrics_and_one_record_without_content() {
        let logged = Logged::new(1);
        let provider = MockProvider::new(vec![
            costing("Plan: secretplan", 100, 1),
            costing("secretsummary", 200, 2),
            costing("COMPLETE", 300, 3),
        ]);
        let (id, status) = logged.run("secretprompt", 20, provider).await;
        assert!(matches!(status, TaskStatus::Completed { .. }), "{status:?}");

        let metrics = logged.manager.run_metrics(&id).unwrap();
        assert_eq!(metrics.terminal_reason, "completed");
        assert_eq!(metrics.token_usage.unwrap().total_tokens, 606);
        assert!(metrics.wall_time_ms.is_some());

        let records = logged.records();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record["schema_version"], 1);
        assert_eq!(record["task_id"], id.0);
        assert_eq!(record["kind"], "repo");
        assert_eq!(record["identity"], Value::Null);
        assert_eq!(record["model"], "mock-model");
        assert_eq!(record["outcome"], "completed");
        assert_eq!(record["terminal_reason"], "completed");
        assert_eq!(record["token_usage"]["prompt_tokens"], 600);
        assert_eq!(record["token_usage"]["completion_tokens"], 6);
        assert_eq!(record["wall_time_ms"], json!(metrics.wall_time_ms));
        assert!(record["submitted_at"].is_string());
        assert!(record["finished_at"].is_string());
        assert!(record["harness_revision"]
            .as_str()
            .unwrap()
            .starts_with(env!("CARGO_PKG_VERSION")));
        let key = local_key(&logged.path).unwrap();
        assert_eq!(record["repo"], repo_key(&key, shared_repo()));
        for absent in [
            "episode_id",
            "orchestrator_session_id",
            "merge_base_sha",
            "merge_ours_sha",
            "merge_theirs_sha",
            "shadow",
        ] {
            assert_eq!(record[absent], Value::Null, "{absent}");
        }
        assert_eq!(record["sizes"]["description_chars"], 12);
        assert_eq!(record["sizes"]["result_summary_chars"], 13);
        assert_eq!(record["sizes"]["max_iterations"], 20);
        assert_eq!(record["sizes"]["tool_calls"], 0);
        assert_eq!(record["sizes"]["files_modified"], 0);
        assert_eq!(record["sizes"]["patch_bytes"], 0);
        assert!(record["sizes"]["iterations"].as_u64().unwrap() > 0);
        let text = logged.text();
        for private in ["secret", "example/repo", shared_repo().to_str().unwrap()] {
            assert!(!text.contains(private), "{private}: {text}");
        }
    }

    #[tokio::test]
    async fn a_failed_task_keeps_the_tokens_spent_before_it_failed() {
        let logged = Logged::new(1);
        let provider = MockProvider::new(vec![costing("Plan", 40, 2)]);
        let (id, status) = logged.run("t", 2, provider).await;
        assert!(matches!(status, TaskStatus::Failed { .. }), "{status:?}");
        let metrics = logged.manager.run_metrics(&id).unwrap();
        assert_eq!(metrics.terminal_reason, "MaxIterationsExceeded");
        assert_eq!(metrics.token_usage.unwrap().total_tokens, 42);
        let record = logged.records().remove(0);
        assert_eq!(record["outcome"], "failed");
        assert_eq!(record["terminal_reason"], "MaxIterationsExceeded");
        assert_eq!(record["sizes"]["files_modified"], Value::Null);
        assert_eq!(record.get("error"), None);
    }

    #[tokio::test]
    async fn a_task_refused_before_running_has_no_wall_time_or_tokens() {
        let logged = Logged::new(1);
        let queued = QueuedTask::new("t", shared_repo().to_path_buf(), "HEAD", "m", 3)
            .with_identity_hint(Some("nobody".to_string()));
        let id = logged
            .manager
            .submit_task(queued, MockProvider::new(vec![]))
            .await;
        logged.manager.wait_terminal(&id).await.unwrap();
        let record = logged.records().remove(0);
        assert_eq!(record["terminal_reason"], "IdentityUnavailable");
        assert_eq!(record["identity"], "nobody");
        assert_eq!(record["wall_time_ms"], Value::Null);
        assert_eq!(record["token_usage"], Value::Null);
    }

    #[tokio::test]
    async fn a_queued_task_cancelled_is_recorded_once() {
        let logged = Logged::new(0);
        let id = logged
            .manager
            .submit(
                "t".to_string(),
                shared_repo().to_path_buf(),
                "HEAD".to_string(),
                "m".to_string(),
                3,
                MockProvider::new(vec![]),
            )
            .await;
        logged.manager.cancel(&id).await.unwrap();
        assert!(logged.manager.cancel(&id).await.is_err());
        let metrics = logged.manager.run_metrics(&id).unwrap();
        assert_eq!(metrics.terminal_reason, "cancelled");
        assert_eq!(metrics.wall_time_ms, None);
        let records = logged.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["outcome"], "cancelled");
        assert_eq!(records[0]["sizes"]["iterations"], 0);
    }

    struct StallsAfterOne(Mutex<Option<ChatResponse>>);

    #[async_trait]
    impl ModelProvider for StallsAfterOne {
        async fn chat(&self, _request: ChatRequest) -> ModelResult<ChatResponse> {
            let first = self.0.lock().unwrap().take();
            match first {
                Some(response) => Ok(response),
                None => std::future::pending().await,
            }
        }

        async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
            Ok(vec![])
        }

        async fn health_check(&self) -> ModelResult<()> {
            Ok(())
        }

        fn provider_name(&self) -> &'static str {
            "stalls"
        }
    }

    #[tokio::test]
    async fn a_running_task_cancelled_keeps_its_tokens_and_wall_time() {
        let logged = Logged::new(1);
        let provider = Arc::new(StallsAfterOne(Mutex::new(Some(costing("Plan", 9, 1)))));
        let id = logged
            .manager
            .submit(
                "t".to_string(),
                shared_repo().to_path_buf(),
                "HEAD".to_string(),
                "m".to_string(),
                20,
                provider.clone(),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while provider.0.lock().unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        })
        .await
        .unwrap();
        logged.manager.cancel(&id).await.unwrap();
        let record = logged.records().remove(0);
        assert_eq!(record["outcome"], "cancelled");
        assert_eq!(record["token_usage"]["total_tokens"], 10);
        assert!(record["wall_time_ms"].as_u64().unwrap() >= 50);
    }

    fn failed(error_type: &str) -> TaskStatus {
        TaskStatus::Failed {
            finished_at: Utc::now(),
            error: "secreterror /secret/path".to_string(),
            diagnostics: FailureDiagnostics {
                error_type: error_type.to_string(),
                iterations_completed: 0,
                last_tool_call: None,
                partial_changes: Some("secretpatch".to_string()),
                tool_call_history: vec![],
                last_agent_state: None,
                conversation_snapshot: None,
                denials: vec![],
                action_audit: vec![],
            },
        }
    }

    #[test]
    fn a_parked_entry_is_recorded_only_when_it_really_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let ledger = Ledger::default();
        ledger.log_to(path.clone());
        let queued = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
        ledger.open(&queued);
        for parked in [
            "RestoreAuditFailed",
            "RestoreAuditDeferred",
            "RestoreSessionRegistryFailed",
        ] {
            ledger.observe(&queued.id, &failed(parked));
            assert_eq!(ledger.metrics(&queued.id), None);
        }
        assert!(!path.exists());
        ledger.observe(&queued.id, &failed("RestoreRefused"));
        ledger.observe(&queued.id, &failed("StateError"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(!text.contains("secret"), "{text}");
        let record = pinned_record(text.trim());
        assert_eq!(record["terminal_reason"], "RestoreRefused");
        assert_eq!(record["sizes"]["patch_bytes"], 11);
    }

    #[test]
    fn every_terminal_mcp_result_carries_the_run_metrics() {
        let metrics = RunMetrics {
            token_usage: None,
            wall_time_ms: Some(7),
            terminal_reason: "StateError".to_string(),
        };
        let cancelled = TaskStatus::Cancelled {
            finished_at: Utc::now(),
            iterations_completed: 2,
        };
        for status in [failed("StateError"), cancelled] {
            let wire = task_result_with_metrics("id", &status, Some(&metrics));
            assert_eq!(wire["structuredContent"]["wall_time_ms"], 7, "{wire}");
            assert_eq!(wire["structuredContent"]["token_usage"], Value::Null);
            assert_eq!(wire["structuredContent"]["terminal_reason"], "StateError");
            let plain = task_result_to_call_tool_result("id", &status);
            assert_eq!(plain["structuredContent"].get("wall_time_ms"), None);
        }
        let wire = task_result_with_metrics("id", &failed("StateError"), Some(&metrics));
        assert!(wire["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"wall_time_ms\": 7"));
    }

    #[test]
    fn a_repository_is_keyed_by_origin_and_never_by_a_readable_path() {
        let https = repo_with_origin("https://github.com/Example/Repo.git");
        let ssh = repo_with_origin("git@github.com:example/repo.git");
        let local = repo_with_origin("/srv/private/checkout.git");
        let bare = tempfile::tempdir().unwrap();
        let key = |path: &Path| repo_key(b"one", path);
        assert_eq!(key(https.path()), key(ssh.path()));
        assert_ne!(key(https.path()), repo_key(b"two", https.path()));
        assert_ne!(key(https.path()), key(local.path()));
        assert_ne!(key(local.path()), key(bare.path()));
        for value in [key(local.path()), key(bare.path())] {
            assert_eq!(value.len(), 32);
            assert!(value.chars().all(|c| c.is_ascii_hexdigit()), "{value}");
        }
    }

    #[test]
    fn the_repository_key_is_truncated_hmac_sha_256() {
        assert_eq!(
            keyed_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c7"
        );
    }

    #[test]
    fn the_local_key_is_created_once_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("nested/log.jsonl");
        let key = local_key(&log).unwrap();
        assert_eq!(local_key(&log), Some(key));
        let path = dir.path().join("nested/delegations.key");
        assert_eq!(std::fs::read(&path).unwrap(), key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let other = tempfile::tempdir().unwrap();
        assert_ne!(local_key(&other.path().join("log.jsonl")), Some(key));
    }

    #[test]
    fn an_unusable_key_omits_the_repository_but_keeps_the_record() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("delegations.key"), "short").unwrap();
        let path = dir.path().join("log.jsonl");
        let ledger = Ledger::default();
        ledger.log_to(path.clone());
        let queued = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
        ledger.open(&queued);
        ledger.observe(&queued.id, &failed("StateError"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(pinned_record(text.trim())["repo"], Value::Null);
    }

    #[test]
    fn a_closed_run_drops_its_task_text_and_keeps_only_the_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::default();
        let queued = QueuedTask::new("PROMPT-TEXT", dir.path().to_path_buf(), "HEAD", "m", 3);
        ledger.open(&queued);
        assert!(locked(&ledger.runs)[&queued.id].queued.is_some());
        ledger.observe(&queued.id, &failed("StateError"));
        assert!(locked(&ledger.runs)[&queued.id].queued.is_none());
        assert!(ledger.metrics(&queued.id).is_some());
    }

    #[test]
    fn finished_runs_are_bounded_and_the_oldest_are_forgotten_first() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::default();
        let mut ids = Vec::new();
        for _ in 0..MAX_FINISHED_RUNS + 5 {
            let queued = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
            ledger.open(&queued);
            ledger.observe(&queued.id, &failed("StateError"));
            ids.push(queued.id);
        }
        assert_eq!(locked(&ledger.runs).len(), MAX_FINISHED_RUNS);
        assert_eq!(ledger.metrics(&ids[0]), None);
        assert_eq!(ledger.metrics(&ids[4]), None);
        assert!(ledger.metrics(&ids[5]).is_some());
        assert!(ledger.metrics(ids.last().unwrap()).is_some());
    }

    #[test]
    fn an_unfinished_run_is_never_evicted_by_finished_ones() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::default();
        let open = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
        ledger.open(&open);
        for _ in 0..MAX_FINISHED_RUNS + 2 {
            let queued = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
            ledger.open(&queued);
            ledger.observe(&queued.id, &failed("StateError"));
        }
        assert!(locked(&ledger.runs)[&open.id].queued.is_some());
    }

    #[tokio::test]
    async fn a_run_whose_future_panics_is_closed_and_forgets_its_task_text() {
        let logged = Logged::new(1);
        let provider = MockProvider::with_hook(
            vec![stop_response("x")],
            Box::new(|| panic!("provider failure")),
        );
        let id = logged
            .manager
            .submit(
                "PROMPT-TEXT".to_string(),
                shared_repo().to_path_buf(),
                "HEAD".to_string(),
                "mock-model".to_string(),
                3,
                provider,
            )
            .await;
        let metrics = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(metrics) = logged.manager.run_metrics(&id) {
                    break metrics;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the panicked run was never closed");
        assert_eq!(metrics.terminal_reason, "RunAbandoned");
        let runs = locked(&logged.manager.runner.delegations.runs);
        assert!(runs[&id].queued.is_none());
        drop(runs);
        let records = logged.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["outcome"], "failed");
        assert!(!logged.text().contains("PROMPT-TEXT"));
    }

    struct Gated {
        entered: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
        inner: Arc<MockProvider>,
    }

    impl Gated {
        fn new(responses: Vec<ChatResponse>) -> Arc<Self> {
            Arc::new(Self {
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Semaphore::new(0),
                inner: MockProvider::new(responses),
            })
        }

        async fn entered(&self) {
            tokio::time::timeout(Duration::from_secs(30), self.entered.notified())
                .await
                .expect("the run never reached the model");
        }

        fn open(&self) {
            self.release.add_permits(1024);
        }
    }

    #[async_trait]
    impl ModelProvider for Gated {
        async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
            self.entered.notify_one();
            let _open = self.release.acquire().await.expect("never closed");
            self.inner.chat(request).await
        }

        async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
            self.inner.list_models().await
        }

        async fn health_check(&self) -> ModelResult<()> {
            self.inner.health_check().await
        }

        fn provider_name(&self) -> &'static str {
            self.inner.provider_name()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_contended_cancel_is_recorded_as_cancelled_and_only_once() {
        let logged = Logged::new(1);
        let provider = Gated::new(vec![]);
        let id = logged.submit("t", 3, provider.clone()).await;
        provider.entered().await;
        let contended = logged.manager.runner.progress.read().await;
        let manager = Arc::clone(&logged.manager);
        let task = id.clone();
        let cancel = tokio::spawn(async move { manager.cancel(&task).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(contended);
        cancel.await.unwrap().unwrap();
        let records = logged.records();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["outcome"], "cancelled");
        let metrics = logged.manager.run_metrics(&id).unwrap();
        assert_eq!(metrics.terminal_reason, "cancelled");
    }

    #[test]
    fn a_task_interrupted_by_runtime_shutdown_is_not_recorded() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let logged = runtime.block_on(async {
            let logged = Logged::new(1);
            let provider = Gated::new(vec![]);
            logged.submit("t", 3, provider.clone()).await;
            provider.entered().await;
            logged
        });
        runtime.shutdown_timeout(Duration::from_secs(10));
        assert_eq!(logged.text(), "");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_that_loses_to_completion_still_leaves_the_completed_record() {
        let logged = Logged::new(1);
        let provider = Gated::new(vec![
            stop_response("plan"),
            stop_response("summary"),
            stop_response("COMPLETE"),
        ]);
        let id = logged.submit("t", 20, provider.clone()).await;
        provider.entered().await;
        let contended = logged.manager.runner.bound.read().await;
        provider.open();
        tokio::time::timeout(Duration::from_secs(30), async {
            while !logged.manager.poll(&id).await.unwrap().status.is_terminal() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run never finished");
        logged.manager.cancel(&id).await.unwrap_err();
        drop(contended);
        tokio::time::timeout(Duration::from_secs(30), async {
            while logged.text().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the completed run was never recorded");
        let records = logged.records();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["outcome"], "completed");
    }

    #[test]
    fn stale_key_temporaries_are_removed_and_fresh_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("delegations.tmp1");
        let fresh = dir.path().join("delegations.tmp2");
        let other = dir.path().join("unrelated.tmp3");
        for path in [&stale, &fresh, &other] {
            std::fs::write(path, "x").unwrap();
        }
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(local_key(&dir.path().join("log.jsonl")).is_some());
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(other.exists());
    }

    #[test]
    fn two_racing_publishers_leave_one_complete_key() {
        for _ in 0..40 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(KEY_FILE);
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let (path, barrier) = (path.clone(), Arc::clone(&barrier));
                    std::thread::spawn(move || {
                        barrier.wait();
                        publish_key(&path)
                    })
                })
                .collect();
            for handle in handles {
                assert_eq!(handle.join().unwrap(), Some(()));
            }
            assert_eq!(std::fs::read(&path).unwrap().len(), KEY_BYTES);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_poisoned_ledger_lock_does_not_stop_later_runs_from_closing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Arc::new(Ledger::default());
        let poisoner = Arc::clone(&ledger);
        let _ = std::thread::spawn(move || {
            let _held = poisoner.runs.lock().unwrap();
            panic!("poison the ledger");
        })
        .join();
        assert!(ledger.runs.is_poisoned());
        let queued = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
        ledger.open(&queued);
        ledger.observe(&queued.id, &failed("StateError"));
        assert!(ledger.metrics(&queued.id).is_some());
    }

    #[tokio::test]
    async fn the_stalling_provider_answers_the_non_chat_calls() {
        let provider = StallsAfterOne(Mutex::new(None));
        assert!(provider.list_models().await.unwrap().is_empty());
        provider.health_check().await.unwrap();
        assert_eq!(provider.provider_name(), "stalls");
    }

    #[test]
    fn the_revision_label_appends_a_nonempty_build_revision() {
        assert_eq!(revision_label("1.2.3", Some("abc")), "1.2.3+abc");
        assert_eq!(revision_label("1.2.3", Some("")), "1.2.3");
        assert_eq!(revision_label("1.2.3", None), "1.2.3");
    }

    #[test]
    fn a_repository_is_named_by_its_lowercased_slug_or_else_by_its_path() {
        let path = Path::new("/nonexistent/delegation-test/repo");
        assert_eq!(
            repo_name(Some("Owner/Name".to_string()), path),
            b"owner/name".to_vec()
        );
        assert_eq!(
            repo_name(None, path),
            path.as_os_str().as_encoded_bytes().to_vec()
        );
    }

    #[test]
    fn an_unknown_run_is_not_metered_and_a_pending_status_closes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::default();
        let provider: Arc<dyn ModelProvider> = MockProvider::new(vec![]);
        let same = ledger.meter(&TaskId("unknown".into()), Arc::clone(&provider));
        assert!(std::ptr::eq(
            Arc::as_ptr(&same).cast::<()>(),
            Arc::as_ptr(&provider).cast::<()>()
        ));
        let queued = QueuedTask::new("t", dir.path().to_path_buf(), "HEAD", "m", 3);
        ledger.open(&queued);
        ledger.observe(&queued.id, &TaskStatus::Pending);
        assert_eq!(ledger.metrics(&queued.id), None);
        assert!(locked(&ledger.runs)[&queued.id].queued.is_some());
    }

    #[test]
    fn a_key_path_that_is_not_a_file_and_a_missing_directory_are_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(KEY_FILE)).unwrap();
        assert_eq!(local_key(&dir.path().join("log.jsonl")), None);
        remove_stale_key_temporaries(&dir.path().join("absent"));
    }

    #[cfg(unix)]
    #[test]
    fn the_data_directory_is_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a/b/log.jsonl");
        assert!(local_key(&log).is_some());
        for sub in ["a", "a/b"] {
            let mode = std::fs::metadata(dir.path().join(sub))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{sub}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_key_is_never_visible_in_a_partial_state() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let log = log.clone();
                std::thread::spawn(move || local_key(&log))
            })
            .collect();
        let keys: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(keys.iter().all(Option::is_some));
        assert!(keys.windows(2).all(|pair| pair[0] == pair[1]));
        let leftovers = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(leftovers, 1);
    }

    async fn assign(logged: &Logged, extra: Value) -> Result<TaskId, String> {
        let mut params = json!({
            "description": "t",
            "repo_path": shared_repo().to_str().unwrap(),
            "identity": "rust-implementer",
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let provider: Arc<dyn ModelProvider> = MockProvider::new(vec![]);
        let wire = handle_assign_task(
            &params,
            &logged.manager,
            &provider,
            &fixture_gate(),
            3,
            None,
        )
        .await
        .map_err(|e| e.message)?;
        Ok(TaskId(wire["taskId"].as_str().unwrap().to_string()))
    }

    #[tokio::test]
    async fn the_callers_correlation_arguments_reach_only_that_tasks_record() {
        let logged = Logged::new(0);
        let context = json!({
            "episode_id": "ep-2026:1",
            "orchestrator_session_id": "0f3a_b.c",
            "merge_base_sha": "0123abc",
            "merge_ours_sha": "a".repeat(40),
            "merge_theirs_sha": "B".repeat(64),
            "shadow": true,
        });
        let with = assign(&logged, context.clone()).await.unwrap();
        let without = assign(&logged, json!({"shadow": null})).await.unwrap();
        logged.manager.cancel(&with).await.unwrap();
        logged.manager.cancel(&without).await.unwrap();
        let records = logged.records();
        for (key, value) in context.as_object().unwrap() {
            assert_eq!(&records[0][key], value, "{key}");
            assert_eq!(records[1][key], Value::Null, "{key}");
        }
    }

    #[tokio::test]
    async fn a_correlation_argument_that_could_carry_content_is_refused() {
        let logged = Logged::new(0);
        for (key, value) in [
            ("episode_id", json!("/home/someone/repo")),
            ("episode_id", json!("two words")),
            ("episode_id", json!("")),
            ("orchestrator_session_id", json!("x".repeat(129))),
            ("orchestrator_session_id", json!(7)),
            ("merge_base_sha", json!("main")),
            ("merge_ours_sha", json!("abc123")),
            ("merge_theirs_sha", json!("a".repeat(65))),
            ("shadow", json!("yes")),
        ] {
            let mut extra = json!({});
            extra[key] = value.clone();
            let refused = assign(&logged, extra).await.unwrap_err();
            assert!(refused.starts_with(key), "{key} {value}: {refused}");
        }
        assert!(logged.manager.list().await.is_empty());
    }

    #[tokio::test]
    async fn an_unwritable_log_does_not_change_the_task_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let logged = Logged::new(1);
        logged
            .manager
            .record_delegations(Some(blocker.join("log.jsonl")));
        let provider = MockProvider::new(vec![
            stop_response("Plan"),
            stop_response("done"),
            stop_response("COMPLETE"),
        ]);
        let (id, status) = logged.run("t", 20, provider).await;
        assert!(matches!(status, TaskStatus::Completed { .. }), "{status:?}");
        assert!(logged.manager.run_metrics(&id).is_some());
    }

    #[tokio::test]
    async fn without_a_log_location_metrics_are_kept_and_nothing_is_written() {
        let logged = Logged::new(0);
        let manager = TaskManager::new(0);
        manager.record_delegations(None);
        let id = manager
            .submit(
                "t".to_string(),
                shared_repo().to_path_buf(),
                "HEAD".to_string(),
                "m".to_string(),
                3,
                MockProvider::new(vec![]),
            )
            .await;
        manager.cancel(&id).await.unwrap();
        assert!(manager.run_metrics(&id).is_some());
        assert!(!logged.path.exists());
    }
}
