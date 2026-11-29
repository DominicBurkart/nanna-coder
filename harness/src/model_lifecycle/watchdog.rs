use super::lock::{self, Attempt, LockFile, LockMode};
use super::transaction::{check_store, published_config, Model, CTL, WATCHDOG};
use super::{
    ContainerState, LifecycleConfig, LifecycleError, LockDomain, ModelKey, ModelRuntime,
    MonotonicTimer, PodmanRuntime, Timer,
};
use std::path::PathBuf;
use std::time::Duration;

/// The line a new watchdog prints on stdout once it holds its lock.
pub const WATCHDOG_READY: &str = "nanna-model-watchdog-ready";
/// The hidden `nanna` subcommand that runs a watchdog.
pub const WATCHDOG_SUBCOMMAND: &str = "__model-watchdog";

const ARGUMENTS: usize = 9;
const SHORTEST_PAUSE: Duration = Duration::from_millis(10);
const OVERDUE_PAUSE: Duration = Duration::from_secs(1);

/// Everything a watchdog process needs to know.
///
/// ```
/// # #[cfg(unix)]
/// # fn main() -> Result<(), harness::model_lifecycle::LifecycleError> {
/// use harness::model_lifecycle::{LifecycleConfig, ModelKey, WatchdogRequest};
///
/// let request = WatchdogRequest {
///     lock_dir: "/run/user/1000/nanna-model-lifecycle".into(),
///     model: ModelKey::parse("llama3")?,
///     config: LifecycleConfig::default(),
/// };
/// assert_eq!(WatchdogRequest::from_args(&request.to_args())?, request);
/// # Ok(())
/// # }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogRequest {
    /// The lock directory.
    pub lock_dir: PathBuf,
    /// The watched model.
    pub model: ModelKey,
    /// Time bounds, shared with the leaser.
    pub config: LifecycleConfig,
}

impl WatchdogRequest {
    /// Command-line form; no argument starts with `-`.
    pub fn to_args(&self) -> Vec<String> {
        let config = &self.config;
        let duration = |key: &str, value: Duration| {
            format!("{key}={}.{:09}", value.as_secs(), value.subsec_nanos())
        };
        vec![
            format!("lock-dir={}", self.lock_dir.to_string_lossy()),
            format!("model={}", self.model),
            duration("heartbeat-ttl", config.heartbeat_ttl),
            duration("heartbeat-interval", config.heartbeat_interval),
            duration("stop-grace", config.stop_grace),
            duration("startup-timeout", config.startup_timeout),
            duration("lock-timeout", config.lock_timeout),
            duration("poll-interval", config.poll_interval),
            duration("watchdog-start-timeout", config.watchdog_start_timeout),
        ]
    }

    /// Parses [`WatchdogRequest::to_args`]; anything else is [`LifecycleError::InvalidConfig`].
    pub fn from_args(args: &[String]) -> Result<Self, LifecycleError> {
        let malformed =
            |what: &str| LifecycleError::InvalidConfig(format!("watchdog argument: {what}"));
        if args.len() != ARGUMENTS {
            return Err(malformed("wrong number of arguments"));
        }
        let mut rest = args.iter();
        let mut value = |key: &str| {
            rest.next()
                .and_then(|arg| arg.strip_prefix(key))
                .and_then(|arg| arg.strip_prefix('='))
                .ok_or_else(|| malformed(key))
        };
        let lock_dir = PathBuf::from(value("lock-dir")?);
        if !lock_dir.is_absolute() {
            return Err(malformed("lock-dir is not absolute"));
        }
        let name = value("model")?;
        let model = ModelKey::parse(name)
            .ok()
            .filter(|key| key.as_str() == name)
            .ok_or_else(|| malformed("model is not a canonical key"))?;
        let mut duration = |key: &str| {
            value(key).and_then(|text| parse_duration(text).ok_or_else(|| malformed(key)))
        };
        let config = LifecycleConfig {
            heartbeat_ttl: duration("heartbeat-ttl")?,
            heartbeat_interval: duration("heartbeat-interval")?,
            stop_grace: duration("stop-grace")?,
            startup_timeout: duration("startup-timeout")?,
            lock_timeout: duration("lock-timeout")?,
            poll_interval: duration("poll-interval")?,
            watchdog_start_timeout: duration("watchdog-start-timeout")?,
        };
        config.validate()?;
        Ok(Self {
            lock_dir,
            model,
            config,
        })
    }
}

fn parse_duration(text: &str) -> Option<Duration> {
    let (secs, nanos) = text.split_once('.')?;
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(secs) || !digits(nanos) || nanos.len() != 9 {
        return None;
    }
    Some(Duration::new(secs.parse().ok()?, nanos.parse().ok()?))
}

/// Starts a watchdog and returns once it holds its lock.
pub trait WatchdogSpawner: Send + Sync {
    /// Starts a watchdog for `request`.
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError>;
}

/// Spawns the watchdog as a detached process in its own session.
///
/// ```no_run
/// use harness::model_lifecycle::ProcessSpawner;
///
/// let inside_the_nanna_binary = ProcessSpawner::current_exe();
/// let elsewhere = ProcessSpawner::new(
///     "/usr/local/bin/nanna".into(),
///     vec!["__model-watchdog".to_string()],
/// );
/// ```
#[derive(Debug, Clone)]
pub struct ProcessSpawner {
    program: PathBuf,
    prefix_args: Vec<String>,
}

impl ProcessSpawner {
    /// Runs `program prefix_args... request.to_args()...`.
    pub fn new(program: PathBuf, prefix_args: Vec<String>) -> Self {
        Self {
            program,
            prefix_args,
        }
    }

    /// Runs the current executable's hidden watchdog subcommand. Only the `nanna`
    /// binary has it.
    pub fn current_exe() -> Self {
        Self::new(
            PathBuf::from("/proc/self/exe"),
            vec![WATCHDOG_SUBCOMMAND.to_string()],
        )
    }
}

#[cfg(unix)]
impl WatchdogSpawner for ProcessSpawner {
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
        use std::process::{Command, Stdio};

        let unavailable = LifecycleError::WatchdogUnavailable;
        if request.lock_dir.to_str().is_none() {
            return Err(unavailable("the lock directory is not UTF-8".to_string()));
        }
        let mut command = Command::new(&self.program);
        command
            .args(&self.prefix_args)
            .args(request.to_args())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .current_dir("/");
        let mut child = command
            .spawn()
            .map_err(|error| unavailable(format!("spawn failed: {error}")))?;
        match super::sys::await_line(
            &mut child,
            WATCHDOG_READY,
            request.config.watchdog_start_timeout,
        ) {
            Ok(()) => {
                let reaper = std::thread::Builder::new()
                    .name("nanna-model-reaper".to_string())
                    .spawn(move || child.wait());
                if let Err(error) = reaper {
                    tracing::warn!(%error, "the watchdog will not be reaped");
                }
                Ok(())
            }
            Err(error) => {
                super::sys::kill_and_reap(child);
                Err(unavailable(error.to_string()))
            }
        }
    }
}

#[cfg(not(unix))]
impl WatchdogSpawner for ProcessSpawner {
    fn spawn(&self, _request: &WatchdogRequest) -> Result<(), LifecycleError> {
        Err(LifecycleError::Unsupported(format!(
            "not a Unix host: cannot detach {} {:?}",
            self.program.display(),
            self.prefix_args
        )))
    }
}

/// How a watchdog ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogExit {
    /// Another watchdog holds the lock.
    AlreadyRunning,
    /// Nobody holds the model and no owned container remains.
    Finished,
}

fn claim(attempt: Attempt) -> std::io::Result<Option<LockFile>> {
    match attempt {
        Attempt::Locked(own) => Ok(Some(own)),
        Attempt::Busy => Ok(None),
        Attempt::Replaced => Err(std::io::Error::other(
            "the watchdog lock file keeps being replaced",
        )),
    }
}

/// Watches one model until nobody holds it and its container is gone.
///
/// `ready` is called once, after the watchdog lock is taken. Later errors are
/// retried forever; only a failure before `ready` is returned. From its next round
/// on, the watchdog follows the configuration of the latest acquire that reached
/// the model's container, in place of the one in `request`.
///
/// ```
/// # #[cfg(unix)]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use harness::model_lifecycle::fake::FsRuntime;
/// use harness::model_lifecycle::*;
/// use std::os::unix::fs::PermissionsExt;
///
/// let root = std::env::temp_dir().join(format!("nanna-watchdog-doc-{}", std::process::id()));
/// let locks = root.join("locks");
/// std::fs::create_dir_all(&locks)?;
/// std::fs::set_permissions(&locks, std::fs::Permissions::from_mode(0o700))?;
/// let request = WatchdogRequest {
///     lock_dir: locks,
///     model: ModelKey::parse("llama3")?,
///     config: LifecycleConfig::default(),
/// };
/// let runtime = FsRuntime::open(root.join("runtime"))?;
/// let mut ready = 0;
/// let exit = run_watchdog(&request, &runtime, &MonotonicTimer::new(), &mut || ready += 1)?;
/// assert_eq!((exit, ready), (WatchdogExit::Finished, 1));
/// std::fs::remove_dir_all(&root)?;
/// # Ok(())
/// # }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
pub fn run_watchdog(
    request: &WatchdogRequest,
    runtime: &dyn ModelRuntime,
    timer: &dyn Timer,
    ready: &mut dyn FnMut(),
) -> Result<WatchdogExit, LifecycleError> {
    let mut config = request.config.clone();
    config.validate()?;
    let domain = LockDomain::open(&request.lock_dir)?;
    let name = request.model.container_name();
    let attempt = lock::attempt(&domain.file(&name, WATCHDOG), LockMode::Exclusive)?;
    let Some(own) = claim(attempt)? else {
        return Ok(WatchdogExit::AlreadyRunning);
    };
    ready();
    let ctl_path = domain.file(&name, CTL);
    let mut last_beat: Option<Duration> = None;
    loop {
        timer.pause(until_next_round(&config, last_beat, timer.elapsed()));
        let locked = lock::lock_within(&ctl_path, LockMode::Exclusive, timer, config.lock_timeout);
        let round = locked.and_then(|ctl| {
            if let Some(published) = published_config(&domain, &request.model, &name) {
                config = published;
            }
            let model = Model {
                domain: &domain,
                key: &request.model,
                name: &name,
                runtime,
                config: &config,
            };
            if model.is_unheld()? {
                check_store(&domain, runtime)?;
                model.remove_owned()?;
                return Ok(Some(ctl));
            }
            let now = timer.elapsed();
            let due =
                last_beat.is_none_or(|last| now.saturating_sub(last) >= config.heartbeat_interval);
            if due && beat(&model)? {
                last_beat = Some(now);
            }
            Ok(None)
        });
        match round {
            Ok(Some(ctl)) => {
                drop(own);
                drop(ctl);
                return Ok(WatchdogExit::Finished);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(container = %name, %error, "watchdog round failed");
            }
        }
    }
}

fn until_next_round(
    config: &LifecycleConfig,
    last_beat: Option<Duration>,
    now: Duration,
) -> Duration {
    let until_beat = last_beat
        .map(|last| {
            last.saturating_add(config.heartbeat_interval)
                .saturating_sub(now)
        })
        .filter(|left| !left.is_zero())
        .unwrap_or_else(|| config.heartbeat_interval.min(OVERDUE_PAUSE));
    config.poll_interval.min(until_beat.max(SHORTEST_PAUSE))
}

fn beat(model: &Model<'_>) -> Result<bool, LifecycleError> {
    let Some(record) = model.runtime.inspect(model.name)? else {
        return Ok(false);
    };
    if !model.owns(&record)
        || record.state != ContainerState::Running
        || model.pending_removal()?.as_ref() == Some(&record.id)
    {
        return Ok(false);
    }
    check_store(model.domain, model.runtime)?;
    model.runtime.heartbeat(&record.id)?;
    Ok(true)
}

/// Cuts a watchdog process loose from its spawner: starts a new session and closes
/// every descriptor above stderr. A process that already leads its group stays in
/// its session.
///
/// # Safety
///
/// Call it first thing in a new process, before anything owns a descriptor above
/// stderr.
///
/// ```no_run
/// use harness::model_lifecycle::detach_watchdog;
///
/// unsafe { detach_watchdog() };
/// ```
pub unsafe fn detach_watchdog() {
    #[cfg(unix)]
    super::sys::detach();
}

/// Body of `nanna __model-watchdog <args...>`.
///
/// Prints [`WATCHDOG_READY`] as its only stdout, then points stdout at the null device.
///
/// ```
/// use harness::model_lifecycle::{watchdog_main, LifecycleError};
///
/// let refused = watchdog_main(&["garbage".to_string()]);
/// assert!(matches!(refused, Err(LifecycleError::InvalidConfig(_))));
/// ```
pub fn watchdog_main(args: &[String]) -> Result<(), LifecycleError> {
    let request = WatchdogRequest::from_args(args)?;
    run_watchdog(
        &request,
        &PodmanRuntime::system(),
        &MonotonicTimer::new(),
        &mut announce_ready,
    )?;
    Ok(())
}

fn announce_ready() {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let announced = writeln!(out, "{WATCHDOG_READY}").and_then(|()| out.flush());
    if let Err(error) = announced {
        tracing::warn!(%error, "the ready line was not delivered");
    }
    #[cfg(unix)]
    if let Err(error) = super::sys::silence_stdout() {
        tracing::warn!(%error, "stdout stays open");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_watchdog_lock_that_keeps_being_replaced_is_an_error_not_a_running_watchdog() {
        assert!(claim(Attempt::Replaced).is_err());
        assert!(matches!(claim(Attempt::Busy), Ok(None)));
    }
}
