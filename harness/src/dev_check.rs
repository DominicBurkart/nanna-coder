use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
pub const REQUESTS: &str = "requests";
pub const NO_RUN_CHECKS: &str = "the installed nanna command cannot run `run_checks`, because it cannot start the dev container a verifier needs; use a nanna built from source";

const REPLY_DEADLINE: Duration = Duration::from_secs(2100);
const HOST_GRACE: Duration = Duration::from_secs(60);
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevCheck {
    channel: PathBuf,
    worktree: PathBuf,
    commit: String,
    grace: Duration,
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
        Self {
            channel,
            worktree,
            commit,
            grace,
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
        let id = uuid::Uuid::new_v4().simple().to_string();
        let line = request_line(&id, verb, package, filter)?;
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
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostChecks {
    check: Option<Arc<DevCheck>>,
}

impl HostChecks {
    pub fn new(check: Option<DevCheck>) -> Self {
        let check = check.map(Arc::new);
        Self { check }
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
        let check = match (set(CHANNEL_ENV), set(WORKTREE_ENV)) {
            (Some(channel), Some(worktree)) if !commit.is_empty() => {
                Some(DevCheck::new(channel, worktree, commit))
            }
            _ => None,
        };
        Some(Self::new(check))
    }
    pub fn served(&self) -> Option<Arc<DevCheck>> {
        self.check.clone()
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
