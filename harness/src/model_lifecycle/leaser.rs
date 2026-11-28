use super::lock::{self, Attempt, FileIdentity, LockFile, LockMode};
use super::transaction::{check_store, Model, CTL, LEASE, WATCHDOG};
use super::{
    ContainerState, HealthProbe, Heartbeat, Launch, LifecycleConfig, LifecycleError, LockDomain,
    ModelKey, ModelRuntime, ModelSpec, Readiness, RuntimeError, Timer, WatchdogRequest,
    WatchdogSpawner, MODEL_LABEL, SPEC_LABEL,
};
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What [`ModelLease::release`] did with the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Released {
    /// The container was removed before returning.
    Stopped,
    /// Other leases exist, so the container stays.
    StillHeld,
    /// There was no owned container left.
    AlreadyAbsent,
}

struct Shared {
    domain: LockDomain,
    config: LifecycleConfig,
    runtime: Arc<dyn ModelRuntime>,
    probe: Arc<dyn HealthProbe>,
    watchdog: Arc<dyn WatchdogSpawner>,
    timer: Arc<dyn Timer>,
}

impl Shared {
    fn model<'a>(&'a self, key: &'a ModelKey, name: &'a str) -> Model<'a> {
        Model {
            domain: &self.domain,
            key,
            name,
            runtime: self.runtime.as_ref(),
            config: &self.config,
        }
    }
}

/// Hands out leases on shared model containers.
///
/// Every call is synchronous; async callers use `spawn_blocking`. A lease is
/// held until [`ModelLease::release`] or drop.
///
/// ```
/// # #[cfg(unix)]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use harness::model_lifecycle::fake::FsRuntime;
/// use harness::model_lifecycle::*;
/// use std::os::unix::fs::PermissionsExt;
/// use std::sync::{mpsc, Arc};
///
/// struct InThread(FsRuntime);
///
/// impl WatchdogSpawner for InThread {
///     fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
///         let (runtime, request) = (self.0.clone(), request.clone());
///         let (ready, wait) = mpsc::channel();
///         std::thread::spawn(move || {
///             run_watchdog(&request, &runtime, &MonotonicTimer::new(), &mut || {
///                 let _ = ready.send(());
///             })
///         });
///         wait.recv()
///             .map_err(|error| LifecycleError::WatchdogUnavailable(error.to_string()))
///     }
/// }
///
/// let root = std::env::temp_dir().join(format!("nanna-leaser-doc-{}", std::process::id()));
/// let locks = root.join("locks");
/// std::fs::create_dir_all(&locks)?;
/// std::fs::set_permissions(&locks, std::fs::Permissions::from_mode(0o700))?;
/// let runtime = FsRuntime::open(root.join("runtime"))?;
/// let leaser = ModelLeaser::new(
///     LockDomain::open(&locks)?,
///     LifecycleConfig::default(),
///     Arc::new(runtime.clone()),
///     Arc::new(runtime.clone()),
///     Arc::new(InThread(runtime.clone())),
///     Arc::new(MonotonicTimer::new()),
/// )?;
/// let spec = ModelSpec {
///     model: ModelKey::parse("llama3")?,
///     image: "localhost/server:1".to_string(),
///     command: vec!["serve".to_string()],
///     port: 8080,
///     env: Default::default(),
///     volumes: Vec::new(),
///     devices: Vec::new(),
/// };
///
/// let first = leaser.acquire(&spec)?;
/// let second = leaser.acquire(&spec)?;
/// assert_eq!(first.container_id(), second.container_id());
/// assert_eq!(first.release()?, Released::StillHeld);
/// assert_eq!(second.release()?, Released::Stopped);
/// assert!(leaser.sweep()?.is_empty());
/// std::fs::remove_dir_all(&root)?;
/// # Ok(())
/// # }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
pub struct ModelLeaser {
    shared: Arc<Shared>,
}

impl fmt::Debug for ModelLeaser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelLeaser")
            .field("domain", &self.shared.domain)
            .field("config", &self.shared.config)
            .finish_non_exhaustive()
    }
}

impl ModelLeaser {
    /// Builds a leaser, rejecting an invalid configuration.
    pub fn new(
        domain: LockDomain,
        config: LifecycleConfig,
        runtime: Arc<dyn ModelRuntime>,
        probe: Arc<dyn HealthProbe>,
        watchdog: Arc<dyn WatchdogSpawner>,
        timer: Arc<dyn Timer>,
    ) -> Result<Self, LifecycleError> {
        config.validate()?;
        Ok(Self {
            shared: Arc::new(Shared {
                domain,
                config,
                runtime,
                probe,
                watchdog,
                timer,
            }),
        })
    }

    /// Takes a lease, starting the model's container if none is running.
    ///
    /// Returns only after the container answered the health probe. A failed call
    /// leaves no lease held.
    pub fn acquire(&self, spec: &ModelSpec) -> Result<ModelLease, LifecycleError> {
        let shared = &self.shared;
        let launch = Launch::plan(&shared.domain, spec, &shared.config)?;
        let model = shared.model(&spec.model, &launch.name);
        let _ctl = model.lock_ctl(shared.timer.as_ref())?;
        check_store(&shared.domain, shared.runtime.as_ref())?;
        let others = !model.is_unheld()?;
        let held = lock::lock_within(
            &shared.domain.file(&launch.name, LEASE),
            LockMode::Shared,
            shared.timer.as_ref(),
            shared.config.lock_timeout,
        )?;
        self.ensure_watchdog(&spec.model, &launch.name)?;
        let mut beat = None;
        match self.establish(&model, &launch, &held, others, &mut beat) {
            Ok((endpoint, beat)) => Ok(ModelLease {
                shared: Arc::clone(shared),
                key: spec.model.clone(),
                name: launch.name.clone(),
                container: beat.container.clone(),
                endpoint,
                lost: Arc::clone(&beat.lost),
                beat: Some(beat),
                held: Some(held),
            }),
            Err(error) => {
                if let Some(beat) = beat {
                    beat.stop();
                }
                drop(held);
                if !matches!(error, LifecycleError::UnusableState { .. }) {
                    if let Err(cleanup) = remove_if_unheld(&model) {
                        tracing::warn!(
                            container = %launch.name,
                            error = %cleanup,
                            "cleanup after a failed acquire failed"
                        );
                    }
                }
                Err(error)
            }
        }
    }

    /// Removes every container of this lock domain that nobody holds, returning their names.
    ///
    /// Models whose control lock is busy are skipped. Every container is tried; the
    /// first failure is returned.
    pub fn sweep(&self) -> Result<Vec<String>, LifecycleError> {
        let shared = &self.shared;
        check_store(&shared.domain, shared.runtime.as_ref())?;
        let mut removed = Vec::new();
        let mut failure = None;
        for name in shared.runtime.list(&shared.domain.label())? {
            match self.sweep_one(&name) {
                Ok(true) => removed.push(name),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(container = %name, %error, "sweep failed");
                    failure.get_or_insert(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(removed),
        }
    }

    fn sweep_one(&self, name: &str) -> Result<bool, LifecycleError> {
        let shared = &self.shared;
        let Some(seen) = shared.runtime.inspect(name)? else {
            return Ok(false);
        };
        let Some(key) = seen
            .labels
            .get(MODEL_LABEL)
            .and_then(|label| ModelKey::parse(label).ok())
            .filter(|key| key.container_name() == name)
        else {
            return Ok(false);
        };
        let model = shared.model(&key, name);
        if !model.owns(&seen) {
            return Ok(false);
        }
        let ctl = shared.domain.file(name, CTL);
        let Some(_ctl) = lock::try_lock(&ctl, LockMode::Exclusive)? else {
            return Ok(false);
        };
        if !model.is_unheld()? {
            return Ok(false);
        }
        check_store(&shared.domain, shared.runtime.as_ref())?;
        model.remove_owned()
    }

    fn ensure_watchdog(&self, key: &ModelKey, name: &str) -> Result<(), LifecycleError> {
        let shared = &self.shared;
        let path = shared.domain.file(name, WATCHDOG);
        let is_watched = || watched(lock::attempt(&path, LockMode::Exclusive)?);
        if is_watched()? {
            return Ok(());
        }
        let request = WatchdogRequest {
            lock_dir: shared.domain.dir().to_path_buf(),
            model: key.clone(),
            config: shared.config.clone(),
        };
        if let Err(error) = shared.watchdog.spawn(&request) {
            if matches!(is_watched(), Ok(true)) {
                tracing::warn!(container = %name, %error, "another watchdog holds the lock");
                return Ok(());
            }
            return Err(match error {
                LifecycleError::WatchdogUnavailable(_) => error,
                other => LifecycleError::WatchdogUnavailable(other.to_string()),
            });
        }
        if !is_watched()? {
            return Err(LifecycleError::WatchdogUnavailable(
                "the spawned watchdog does not hold its lock".to_string(),
            ));
        }
        Ok(())
    }

    fn establish(
        &self,
        model: &Model<'_>,
        launch: &Launch,
        held: &LockFile,
        others: bool,
        beat: &mut Option<Heartbeater>,
    ) -> Result<(SocketAddr, Heartbeater), LifecycleError> {
        let shared = &self.shared;
        let runtime = shared.runtime.as_ref();
        let name = model.name;
        let exited = || LifecycleError::Exited {
            name: name.to_string(),
        };
        let identity = held.identity()?;
        model.finish_removal()?;
        let start = shared.timer.elapsed();
        let pause = || shared.timer.pause(shared.config.poll_interval);
        let mut ran = false;
        let mut created: Option<String> = None;
        let mut waiting_for: Option<String> = None;
        loop {
            if let Some(reason) = &waiting_for {
                if shared.timer.elapsed().saturating_sub(start) >= shared.config.startup_timeout {
                    return Err(LifecycleError::Unhealthy {
                        name: name.to_string(),
                        reason: reason.clone(),
                    });
                }
            }
            let inspected = match runtime.inspect(name) {
                Ok(inspected) => inspected,
                Err(error) => {
                    waiting_for = Some(format!("inspect failed: {error}"));
                    pause();
                    continue;
                }
            };
            let Some(record) = inspected else {
                if ran {
                    return Err(exited());
                }
                match runtime.run(launch) {
                    Ok(()) => ran = true,
                    Err(RuntimeError::NameInUse(_)) => {
                        waiting_for = Some("the container name stays in use".to_string());
                        pause();
                    }
                    Err(error) => return Err(error.into()),
                }
                continue;
            };
            if !model.owns(&record) {
                return Err(LifecycleError::NotOwned {
                    name: name.to_string(),
                });
            }
            if ran && *created.get_or_insert_with(|| record.id.clone()) != record.id {
                return Err(exited());
            }
            if matches!(
                record.state,
                ContainerState::Paused | ContainerState::Unknown(_)
            ) {
                return Err(LifecycleError::UnusableState {
                    name: name.to_string(),
                    state: record.state,
                });
            }
            if record.labels.get(SPEC_LABEL) != launch.labels.get(SPEC_LABEL) {
                if others {
                    return Err(LifecycleError::SpecConflict {
                        name: name.to_string(),
                    });
                }
                model.remove(&record.id)?;
                waiting_for = Some("a container with another spec was removed".to_string());
                continue;
            }
            if record.state == ContainerState::Stopped {
                if ran {
                    return Err(exited());
                }
                model.remove(&record.id)?;
                waiting_for = Some("a stopped container was removed".to_string());
                continue;
            }
            if let Some(stale) = beat.take_if(|beat| beat.container != record.id || beat.is_lost())
            {
                stale.stop();
            }
            if beat.is_none() {
                match runtime.heartbeat(&record.id) {
                    Ok(Heartbeat::Alive) => {
                        model.publish_config()?;
                        *beat = Some(Heartbeater::start(
                            Arc::clone(&shared.runtime),
                            record.id.clone(),
                            shared.config.heartbeat_interval,
                            identity.clone(),
                        )?);
                    }
                    Ok(Heartbeat::Expired) => {
                        model.remove(&record.id)?;
                        if ran {
                            return Err(exited());
                        }
                        waiting_for = Some("an expired container was removed".to_string());
                        continue;
                    }
                    Ok(Heartbeat::Gone) => {
                        waiting_for = Some("the container takes no heartbeat".to_string());
                        pause();
                        continue;
                    }
                    Err(error) => {
                        waiting_for = Some(format!("heartbeat failed: {error}"));
                        pause();
                        continue;
                    }
                }
            }
            let Some(endpoint) = record.endpoint else {
                waiting_for = Some("no published endpoint".to_string());
                pause();
                continue;
            };
            match shared.probe.probe(endpoint, model.key) {
                Readiness::Ready => {
                    let confirmed = runtime.inspect(name);
                    if !identity.still_named() {
                        return Err(io::Error::other("the lease file was replaced").into());
                    }
                    waiting_for = Some(match confirmed {
                        Ok(again) => {
                            let unchanged = again.is_some_and(|again| {
                                again.id == record.id
                                    && again.state == ContainerState::Running
                                    && again.endpoint == Some(endpoint)
                                    && model.owns(&again)
                            });
                            if unchanged {
                                if let Some(beat) = beat.take_if(|beat| !beat.is_lost()) {
                                    return Ok((endpoint, beat));
                                }
                            }
                            "the container changed during the probe".to_string()
                        }
                        Err(error) => format!("inspect failed: {error}"),
                    });
                }
                Readiness::ModelMissing => {
                    return Err(LifecycleError::ModelMissing {
                        model: model.key.to_string(),
                    });
                }
                Readiness::NotReady(why) => waiting_for = Some(why),
            }
            pause();
        }
    }
}

fn watched(attempt: Attempt) -> Result<bool, LifecycleError> {
    match attempt {
        Attempt::Locked(_) => Ok(false),
        Attempt::Busy => Ok(true),
        Attempt::Replaced => Err(LifecycleError::WatchdogUnavailable(
            "the watchdog lock file keeps being replaced".to_string(),
        )),
    }
}

fn remove_if_unheld(model: &Model<'_>) -> Result<(), LifecycleError> {
    if model.is_unheld()? {
        model.remove_owned()?;
    }
    Ok(())
}

struct Heartbeater {
    container: String,
    lost: Arc<AtomicBool>,
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Heartbeater {
    fn start(
        runtime: Arc<dyn ModelRuntime>,
        container: String,
        interval: Duration,
        lease: FileIdentity,
    ) -> io::Result<Self> {
        let lost = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&lost);
        let id = container.clone();
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("nanna-model-beat".to_string())
            .spawn(move || {
                let mut wait = interval;
                while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                    let began = Instant::now();
                    if !lease.still_named()
                        || matches!(
                            runtime.heartbeat(&id),
                            Ok(Heartbeat::Gone | Heartbeat::Expired)
                        )
                    {
                        flag.store(true, Ordering::SeqCst);
                        return;
                    }
                    wait = interval.saturating_sub(began.elapsed());
                }
            })?;
        Ok(Self {
            container,
            lost,
            stop,
            thread,
        })
    }

    fn is_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    fn stop(self) {
        drop(self.stop);
        if self.thread.join().is_err() {
            tracing::warn!(container = %self.container, "the heartbeat thread panicked");
        }
    }
}

/// One hold on a model's container.
///
/// Dropping it frees the hold without calling the runtime; the watchdog then removes
/// a container nobody holds. [`ModelLease::release`] removes it before returning.
///
/// ```no_run
/// use harness::model_lifecycle::{LifecycleError, ModelLeaser, ModelSpec, Released};
///
/// fn serve(leaser: &ModelLeaser, spec: &ModelSpec) -> Result<Released, LifecycleError> {
///     let lease = leaser.acquire(spec)?;
///     println!("{} serves {}", lease.base_url(), lease.model());
///     if lease.is_lost() {
///         println!("acquire again to repair the model");
///     }
///     lease.release()
/// }
/// ```
pub struct ModelLease {
    shared: Arc<Shared>,
    key: ModelKey,
    name: String,
    container: String,
    endpoint: SocketAddr,
    lost: Arc<AtomicBool>,
    beat: Option<Heartbeater>,
    held: Option<LockFile>,
}

impl fmt::Debug for ModelLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelLease")
            .field("model", &self.key)
            .field("container", &self.container)
            .field("endpoint", &self.endpoint)
            .field("lost", &self.is_lost())
            .finish_non_exhaustive()
    }
}

impl ModelLease {
    /// The leased model.
    pub fn model(&self) -> &ModelKey {
        &self.key
    }

    /// ID of the container that was probed.
    pub fn container_id(&self) -> &str {
        &self.container
    }

    /// Loopback address of the server.
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    /// `http://<endpoint>`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.endpoint)
    }

    /// Whether a heartbeat found the container or the lease file gone. Never reverts.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// Ends the lease and removes the container if this was the last one.
    ///
    /// The lease is given up even when an error is returned.
    pub fn release(mut self) -> Result<Released, LifecycleError> {
        if let Some(beat) = self.beat.take() {
            beat.stop();
        }
        drop(self.held.take());
        let model = self.shared.model(&self.key, &self.name);
        let _ctl = model.lock_ctl(self.shared.timer.as_ref())?;
        check_store(&self.shared.domain, self.shared.runtime.as_ref())?;
        let finished = model.finish_removal()?;
        if !model.is_unheld()? {
            return Ok(Released::StillHeld);
        }
        if model.remove_owned()? || finished.is_some() {
            Ok(Released::Stopped)
        } else {
            Ok(Released::AlreadyAbsent)
        }
    }
}

impl Drop for ModelLease {
    fn drop(&mut self) {
        drop(self.beat.take());
        drop(self.held.take());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_watchdog_lock_that_keeps_being_replaced_is_no_proof_of_a_watchdog() {
        let result = watched(Attempt::Replaced);
        assert!(
            matches!(result, Err(LifecycleError::WatchdogUnavailable(_))),
            "{result:?}"
        );
        assert!(matches!(watched(Attempt::Busy), Ok(true)));
    }
}
