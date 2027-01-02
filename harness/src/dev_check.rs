use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use model::types::{FunctionDefinition, JsonSchema, PropertySchema, SchemaType, ToolDefinition};
use serde_json::{json, Value};
use thiserror::Error;

use crate::effects::EffectClass;
use crate::tools::{Tool, ToolError, ToolRegistry, ToolResult};
pub const COMMIT_ENV: &str = "NANNA_DEV_CHECK_COMMIT";
pub const CHANNEL_ENV: &str = "NANNA_DEV_CHECK_CHANNEL";
pub const WORKTREE_ENV: &str = "NANNA_DEV_CHECK_WORKTREE";
pub const SLOTS_ENV: &str = "NANNA_DEV_CHECK_SLOTS";
pub const NOTE_ENV: &str = "NANNA_DEV_CHECK_NOTE";
pub const REQUESTS: &str = "requests";
pub const NO_RUN_CHECKS: &str = "the installed nanna command cannot run `run_checks`, because it cannot start the dev container a verifier needs; use a nanna built from source";

const REPLY_DEADLINE: Duration = Duration::from_secs(2100);
const HOST_GRACE: Duration = Duration::from_secs(60);
const PROBE_DEADLINE: Duration = Duration::from_secs(60);
const SLOT_WAIT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_PACKAGE_LEN: usize = 64;
const MAX_FILTER_LEN: usize = 100;
const STOPPED: [i32; 2] = [137, 255];
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DevCheckError {
    #[error("not a package name of at most 64 letters, digits, '-' and '_': {0:?}")]
    Package(String),
    #[error("not a test filter of at most 100 letters, digits, '_' and ':': {0:?}")]
    Filter(String),
    #[error("the host is not serving dev container checks: {0}")]
    Unavailable(String),
    #[error("the host did not answer within {0:?}")]
    Deadline(Duration),
    #[error("the host sent a malformed reply")]
    Reply,
    #[error("the task that owned this check has ended")]
    Ended,
    #[error("cargo did not start in the dev container: {0}")]
    NotStarted(String),
}

impl From<DevCheckError> for ToolError {
    fn from(error: DevCheckError) -> Self {
        let message = error.to_string();
        match error {
            DevCheckError::Package(_) | DevCheckError::Filter(_) => {
                ToolError::InvalidArguments { message }
            }
            _ => ToolError::ExecutionFailed { message },
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CargoVerb {
    Check,
    Build,
    BuildRelease,
    Test,
}

impl CargoVerb {
    fn word(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Build => "build",
            Self::BuildRelease => "build-release",
            Self::Test => "test",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoOutput {
    pub exit_code: i32,
    pub output: String,
}

fn plain(text: &str, limit: usize, punctuation: u8) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    text.len() <= limit
        && text.bytes().next().is_some_and(word)
        && text.bytes().all(|b| word(b) || b == punctuation)
}
#[doc = r#"The line that asks the host to run `verb`.

```
use nanna::dev_check::{request_line, CargoVerb};

let line = request_line("id", CargoVerb::Test, Some("demo"), Some("adds")).unwrap();
assert_eq!(line, "id cargo-test demo adds\n");
assert!(request_line("id", CargoVerb::Check, Some("--config"), None).is_err());
```"#]
pub fn request_line(
    id: &str,
    verb: CargoVerb,
    package: Option<&str>,
    filter: Option<&str>,
) -> Result<String, DevCheckError> {
    let package = package.unwrap_or("-");
    if package != "-" && !plain(package, MAX_PACKAGE_LEN, b'-') {
        return Err(DevCheckError::Package(package.to_string()));
    }
    let filter = filter.unwrap_or("-");
    if filter != "-" && !plain(filter, MAX_FILTER_LEN, b':') {
        return Err(DevCheckError::Filter(filter.to_string()));
    }
    let verb = verb.word();
    Ok(format!("{id} cargo-{verb} {package} {filter}\n"))
}

fn parse_reply(bytes: &[u8]) -> Result<CargoOutput, DevCheckError> {
    let text = String::from_utf8_lossy(bytes);
    let (status, output) = text.split_once('\n').ok_or(DevCheckError::Reply)?;
    let code = status.strip_prefix("exit ").ok_or(DevCheckError::Reply)?;
    let exit_code: i32 = code.parse().map_err(|_| DevCheckError::Reply)?;
    let output = output.to_string();
    if (125..=127).contains(&exit_code) {
        return Err(DevCheckError::NotStarted(output));
    }
    Ok(CargoOutput { exit_code, output })
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    options.open(path)?.write_all(line.as_bytes())
}
#[derive(Debug)]
pub struct DevCheck {
    channel: PathBuf,
    worktree: PathBuf,
    commit: String,
    grace: Duration,
    slot: Option<usize>,
    ended: Mutex<bool>,
}

impl DevCheck {
    pub fn new(
        channel: impl Into<PathBuf>,
        worktree: impl Into<PathBuf>,
        commit: impl Into<String>,
    ) -> Self {
        let channel = channel.into();
        let worktree = worktree.into();
        let commit = commit.into();
        let grace = HOST_GRACE;
        let ended = Mutex::new(false);
        Self {
            channel,
            worktree,
            commit,
            grace,
            slot: None,
            ended,
        }
    }
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }
    pub fn worktree(&self) -> &Path {
        &self.worktree
    }
    pub fn commit(&self) -> &str {
        &self.commit
    }

    fn post(&self, line: &str, started: Instant) -> Result<(), DevCheckError> {
        let requests = self.channel.join(REQUESTS);
        while let Err(e) = append_line(&requests, line) {
            if started.elapsed() >= self.grace {
                return Err(DevCheckError::Unavailable(e.to_string()));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        Ok(())
    }
    pub fn run(
        &self,
        verb: CargoVerb,
        package: Option<&str>,
        filter: Option<&str>,
        deadline: Duration,
    ) -> Result<CargoOutput, DevCheckError> {
        let id = new_id();
        let line = request_line(&id, verb, package, filter)?;
        let ended = self.ended.lock().unwrap();
        if *ended {
            return Err(DevCheckError::Ended);
        }
        self.ask(&id, line.trim_end(), deadline)
    }

    fn ask(&self, id: &str, line: &str, deadline: Duration) -> Result<CargoOutput, DevCheckError> {
        let line = match self.slot {
            Some(slot) => format!("{line} {slot} {}\n", self.commit),
            None => format!("{line}\n"),
        };
        let started = Instant::now();
        self.post(&line, started)?;
        let reply = self.channel.join(format!("reply-{id}"));
        while started.elapsed() < deadline {
            if let Ok(bytes) = std::fs::read(&reply) {
                let _ = std::fs::remove_file(&reply);
                return parse_reply(&bytes);
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        Err(DevCheckError::Deadline(deadline))
    }

    fn probe(&self, verb: &str) -> Result<bool, DevCheckError> {
        let id = new_id();
        let line = format!("{id} {verb} - -");
        let reply = self.ask(&id, &line, PROBE_DEADLINE)?;
        Ok(reply.exit_code == 0)
    }

    fn end(&self) -> bool {
        loop {
            let idle = self.ended.try_lock();
            if self.probe("stop") != Ok(true) {
                return false;
            }
            if let Ok(mut ended) = idle {
                *ended = true;
                return true;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[derive(Debug)]
struct Vacancies {
    free: Vec<usize>,
    usable: usize,
}
#[derive(Debug)]
pub struct Slots {
    channel: PathBuf,
    volumes: PathBuf,
    grace: Duration,
    wait: Duration,
    vacancies: Mutex<Vacancies>,
    returned: Condvar,
}

impl Slots {
    pub fn new(channel: impl Into<PathBuf>, volumes: impl Into<PathBuf>, count: usize) -> Self {
        let channel = channel.into();
        let volumes = volumes.into();
        let free: Vec<usize> = (0..count).rev().collect();
        let usable = free.len();
        let vacancies = Mutex::new(Vacancies { free, usable });
        Self {
            channel,
            volumes,
            grace: HOST_GRACE,
            wait: SLOT_WAIT,
            vacancies,
            returned: Condvar::new(),
        }
    }
    pub fn with_patience(mut self, patience: Duration) -> Self {
        self.grace = patience;
        self.wait = patience;
        self
    }

    fn lease(self: &Arc<Self>) -> Option<SlotLease> {
        let vacancies = self.vacancies.lock().unwrap();
        let taken = |v: &mut Vacancies| v.free.is_empty() && v.usable > 0;
        let waited = self
            .returned
            .wait_timeout_while(vacancies, self.wait, taken);
        let slot = waited.unwrap().0.free.pop()?;
        let slots = Arc::clone(self);
        let check = None;
        Some(SlotLease { slots, slot, check })
    }

    fn volume(&self, slot: usize) -> PathBuf {
        self.volumes.join(slot.to_string())
    }

    fn give_back(&self, slot: usize, check: Option<&DevCheck>) {
        let stopped = check.is_none_or(DevCheck::end);
        let entries = std::fs::read_dir(self.volume(slot));
        let empty = entries.is_ok_and(|mut entries| entries.next().is_none());
        let mut vacancies = self.vacancies.lock().unwrap();
        if stopped && empty {
            vacancies.free.push(slot);
        } else {
            tracing::warn!(slot, stopped, empty, "a dev container slot is not reused");
            vacancies.usable -= 1;
        }
        self.returned.notify_all();
    }
}
#[derive(Debug)]
pub struct SlotLease {
    slots: Arc<Slots>,
    slot: usize,
    check: Option<Arc<DevCheck>>,
}

impl SlotLease {
    pub fn worktree(&self) -> PathBuf {
        self.slots.volume(self.slot).join("tree")
    }
    pub fn look_up(&mut self, commit: &str) -> Result<Arc<DevCheck>, String> {
        let worktree = self.worktree();
        let mut check = DevCheck::new(&self.slots.channel, worktree, commit);
        check.grace = self.slots.grace;
        check.slot = Some(self.slot);
        let built = check.probe("image").map_err(|e| e.to_string())?;
        if !built {
            return Err(format!("commit {commit} has no dev container image; to build one, run `nanna dev-image build --commit {commit}` in the repository, then start the task again"));
        }
        let check = Arc::new(check);
        self.check = Some(Arc::clone(&check));
        Ok(check)
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        let slots = Arc::clone(&self.slots);
        let slot = self.slot;
        let check = self.check.take();
        std::thread::spawn(move || slots.give_back(slot, check.as_deref()));
    }
}
#[derive(Debug, Clone, Default)]
pub struct HostChecks {
    check: Option<Arc<DevCheck>>,
    slots: Option<Arc<Slots>>,
    note: Option<String>,
}

impl HostChecks {
    pub fn new(check: Option<DevCheck>) -> Self {
        let check = check.map(Arc::new);
        Self {
            check,
            ..Self::default()
        }
    }
    pub fn with_slots(slots: Slots) -> Self {
        let slots = Some(Arc::new(slots));
        Self {
            slots,
            ..Self::default()
        }
    }
    #[doc = r#"What the installed command told this process, or `None` when it did not start it.

```
use nanna::dev_check::HostChecks;

assert!(HostChecks::from_env(&|_| None).is_none());
let no_image = HostChecks::from_env(&|_| Some("".into())).unwrap();
assert!(no_image.served().is_none());
```"#]
    pub fn from_env(lookup: &dyn Fn(&str) -> Option<OsString>) -> Option<Self> {
        let commit = lookup(COMMIT_ENV)?.to_string_lossy().into_owned();
        let set = |key| lookup(key).filter(|value| !value.is_empty());
        let count = set(SLOTS_ENV).and_then(|count| count.to_str()?.parse().ok());
        let mut checks = match (set(CHANNEL_ENV), set(WORKTREE_ENV), count) {
            (Some(channel), Some(volumes), Some(count)) => {
                Self::with_slots(Slots::new(channel, volumes, count))
            }
            (Some(channel), Some(worktree), None) if !commit.is_empty() => {
                Self::new(Some(DevCheck::new(channel, worktree, commit)))
            }
            _ => Self::default(),
        };
        checks.note = set(NOTE_ENV).map(|note| note.to_string_lossy().into_owned());
        Some(checks)
    }
    pub fn served(&self) -> Option<Arc<DevCheck>> {
        self.check.clone()
    }
    pub fn lease(&self) -> Result<SlotLease, Option<String>> {
        let Some(slots) = &self.slots else {
            return Err(self.note.clone());
        };
        let busy = || Some("no dev container slot is free".to_string());
        slots.lease().ok_or_else(busy)
    }
}
pub fn register(registry: &mut ToolRegistry, root: &Path, check: &Arc<DevCheck>) {
    if !root.join("Cargo.toml").is_file() {
        return;
    }
    for verb in [CargoVerb::Check, CargoVerb::Build, CargoVerb::Test] {
        let check = Arc::clone(check);
        registry.register(Box::new(HostCargoTool { check, verb }));
    }
}

struct HostCargoTool {
    check: Arc<DevCheck>,
    verb: CargoVerb,
}

fn text(description: &str) -> PropertySchema {
    PropertySchema {
        schema_type: SchemaType::String,
        description: Some(description.to_string()),
        items: None,
    }
}

#[async_trait]
impl Tool for HostCargoTool {
    fn definition(&self) -> ToolDefinition {
        let verb = self.verb.word();
        let package = text("Package name (omit for the entire workspace)");
        let mut properties = HashMap::from([("package".to_string(), package)]);
        if self.verb == CargoVerb::Build {
            let release = text("Set to 'true' to build in release mode");
            properties.insert("release".to_string(), release);
        }
        if self.verb == CargoVerb::Test {
            let filter = text("Test name filter (substring match)");
            properties.insert("test_filter".to_string(), filter);
        }
        let description = format!("Run cargo {verb} inside the dev container, without a network. Files it writes are discarded.");
        ToolDefinition {
            function: FunctionDefinition {
                name: self.name().to_string(),
                description,
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some(properties),
                    required: None,
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let named = |key| args.get(key).and_then(Value::as_str).map(str::to_string);
        let package = named("package");
        let filter = named("test_filter").filter(|_| self.verb == CargoVerb::Test);
        let verb = match named("release").as_deref() {
            Some("true") if self.verb == CargoVerb::Build => CargoVerb::BuildRelease,
            _ => self.verb,
        };
        let check = Arc::clone(&self.check);
        let run = move || check.run(verb, package.as_deref(), filter.as_deref(), REPLY_DEADLINE);
        let joined = tokio::task::spawn_blocking(run).await;
        let run = joined.expect("the request thread does not panic")?;
        let mut result = json!({
            "success": run.exit_code == 0,
            "exit_code": run.exit_code,
            "output": run.output,
        });
        if STOPPED.contains(&run.exit_code) {
            result["note"] = json!("stopped, probably by the limit on time or memory");
        }
        Ok(result)
    }

    fn name(&self) -> &str {
        match self.verb {
            CargoVerb::Check => "cargo_check",
            CargoVerb::Build | CargoVerb::BuildRelease => "cargo_build",
            CargoVerb::Test => "cargo_test",
        }
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }
}

#[cfg(test)]
mod tests;
