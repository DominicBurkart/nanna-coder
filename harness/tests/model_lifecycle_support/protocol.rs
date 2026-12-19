use harness::model_lifecycle::fake::{FakeEvent, FakeEventKind, FakeOp, FsRuntime};
use harness::model_lifecycle::{
    run_watchdog, ContainerRecord, ContainerState, HealthProbe, Heartbeat, Launch, LifecycleConfig,
    LifecycleError, LockDomain, ModelKey, ModelLease, ModelLeaser, ModelRuntime, ModelSpec,
    MonotonicTimer, Readiness, Released, RuntimeError, Timer, WatchdogExit, WatchdogRequest,
    WatchdogSpawner, DOMAIN_LABEL, MANAGED_LABEL, MODEL_LABEL,
};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) const TEST_LIMIT: Duration = Duration::from_secs(150);
pub(crate) const WAIT_LIMIT: Duration = Duration::from_secs(40);
pub(crate) const TEARDOWN_LIMIT: Duration = Duration::from_secs(5);
pub(crate) const STAYS_BLOCKED: Duration = Duration::from_millis(400);
pub(crate) const CHECK_EVERY: Duration = Duration::from_millis(5);
pub(crate) const FOREVER: u32 = u32::MAX;

pub(crate) const ALL_OPS: [FakeOp; 7] = [
    FakeOp::StoreIdentity,
    FakeOp::Inspect,
    FakeOp::List,
    FakeOp::Run,
    FakeOp::Heartbeat,
    FakeOp::Remove,
    FakeOp::Probe,
];

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        thread::sleep(CHECK_EVERY);
    }
}

pub(crate) struct Pending<T> {
    pub(crate) done: Receiver<thread::Result<T>>,
}

impl<T: Send + 'static> Pending<T> {
    pub(crate) fn start(work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (sender, done) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(panic::catch_unwind(AssertUnwindSafe(work)));
        });
        Self { done }
    }

    pub(crate) fn assert_blocked(&self, what: &str) {
        match self.done.recv_timeout(STAYS_BLOCKED) {
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("{what}: worker vanished"),
            Ok(Ok(_)) => panic!("{what}: returned although it had to wait"),
            Ok(Err(payload)) => panic::resume_unwind(payload),
        }
    }

    pub(crate) fn finish(self, what: &str) -> T {
        match self.done.recv_timeout(WAIT_LIMIT) {
            Ok(Ok(value)) => value,
            Ok(Err(payload)) => panic::resume_unwind(payload),
            Err(error) => panic!("{what}: did not return: {error}"),
        }
    }
}

pub(crate) type ProbeHook = Box<dyn FnOnce(&FsRuntime) + Send>;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunFault {
    ImageMissing,
    TimedOut,
    NameAlwaysInUse,
    LoseRaceToOwned,
    LoseRaceToForeign,
    VanishAfterRun,
    StopAfterRun,
    TimedOutAfterCreate,
}

#[derive(Debug, Clone)]
pub(crate) struct Call {
    #[allow(dead_code)]
    pub(crate) op: FakeOp,
    #[allow(dead_code)]
    pub(crate) arg: String,
}

pub(crate) struct Spy {
    pub(crate) fs: FsRuntime,
    pub(crate) calls: Mutex<Vec<Call>>,
    pub(crate) run_fault: Mutex<Option<RunFault>>,
    pub(crate) remove_lies: AtomicBool,
    pub(crate) blind_after_remove: AtomicBool,
    pub(crate) fail_after_removing: AtomicBool,
    pub(crate) beats_gone: AtomicBool,
    pub(crate) beats_panic: AtomicBool,
    pub(crate) sabotaged: AtomicUsize,
    pub(crate) probe_hook: Mutex<Option<ProbeHook>>,
    pub(crate) probed: Mutex<Vec<ModelKey>>,
    pub(crate) domain: OnceLock<PathBuf>,
    pub(crate) violations: Mutex<Vec<String>>,
}

impl Spy {
    pub(crate) fn open(dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            fs: FsRuntime::open(dir).expect("fake runtime directory"),
            calls: Mutex::new(Vec::new()),
            run_fault: Mutex::new(None),
            remove_lies: AtomicBool::new(false),
            blind_after_remove: AtomicBool::new(false),
            fail_after_removing: AtomicBool::new(false),
            beats_gone: AtomicBool::new(false),
            beats_panic: AtomicBool::new(false),
            sabotaged: AtomicUsize::new(0),
            probe_hook: Mutex::new(None),
            probed: Mutex::default(),
            domain: OnceLock::new(),
            violations: Mutex::default(),
        })
    }

    pub(crate) fn target(&self, id: &str) -> Option<ContainerRecord> {
        self.fs
            .containers()
            .into_iter()
            .find(|record| record.id == id)
    }

    pub(crate) fn violation(&self, what: String) {
        locked(&self.violations).push(what);
    }

    pub(crate) fn assert_no_violations(&self) {
        let violations = locked(&self.violations).clone();
        assert!(violations.is_empty(), "{violations:#?}");
    }

    pub(crate) fn check_ownership(&self, what: &str, record: &ContainerRecord, locks: &Path) {
        let label = |name: &str| record.labels.get(name).map(String::as_str);
        let model_matches = label(MODEL_LABEL).is_some_and(|model| {
            ModelKey::parse(model).is_ok_and(|key| key.container_name() == record.name)
        });
        if label(MANAGED_LABEL) != Some("1")
            || label(DOMAIN_LABEL) != locks.to_str()
            || !model_matches
        {
            self.violation(format!("{what} of foreign container {record:?}"));
        }
    }

    pub(crate) fn check_removal(&self, id: &str) {
        let Some(locks) = self.domain.get() else {
            return;
        };
        let Some(record) = self.target(id) else {
            return;
        };
        self.check_ownership("removal", &record, locks);
        let file = |extension: &str| locks.join(format!("{}.{extension}", record.name));
        match fs::read_to_string(file("removing")) {
            Ok(text) if text.contains(id) => {}
            other => self.violation(format!("removal of {id} without its record: {other:?}")),
        }
        if is_free(&file("ctl")) {
            self.violation(format!("removal of {id} without holding ctl"));
        }
        if !becomes_shareable(&file("lease")) {
            self.violation(format!("lease held exclusively during removal of {id}"));
        }
    }

    pub(crate) fn check_heartbeat(&self, id: &str) {
        let Some(locks) = self.domain.get() else {
            return;
        };
        if let Some(record) = self.target(id) {
            self.check_ownership("heartbeat", &record, locks);
        }
    }

    pub(crate) fn note(&self, op: FakeOp, arg: &str) {
        locked(&self.calls).push(Call {
            op,
            arg: arg.to_string(),
        });
    }
}

impl ModelRuntime for Spy {
    fn store_identity(&self) -> Result<String, RuntimeError> {
        self.note(FakeOp::StoreIdentity, "");
        self.fs.store_identity()
    }

    fn inspect(&self, name: &str) -> Result<Option<ContainerRecord>, RuntimeError> {
        self.note(FakeOp::Inspect, name);
        self.fs.inspect(name)
    }

    fn list(&self, domain: &str) -> Result<Vec<String>, RuntimeError> {
        self.note(FakeOp::List, domain);
        self.fs.list(domain)
    }

    fn run(&self, launch: &Launch) -> Result<(), RuntimeError> {
        self.note(FakeOp::Run, &launch.name);
        let fault = *locked(&self.run_fault);
        match fault {
            None => self.fs.run(launch),
            Some(RunFault::ImageMissing) => Err(RuntimeError::ImageMissing(launch.image.clone())),
            Some(RunFault::TimedOut) => Err(RuntimeError::TimedOut("podman run".to_string())),
            Some(RunFault::NameAlwaysInUse) => Err(RuntimeError::NameInUse(launch.name.clone())),
            Some(RunFault::LoseRaceToOwned) => {
                *locked(&self.run_fault) = None;
                self.fs
                    .insert(&launch.name, launch.labels.clone(), ContainerState::Running);
                Err(RuntimeError::NameInUse(launch.name.clone()))
            }
            Some(RunFault::LoseRaceToForeign) => {
                *locked(&self.run_fault) = None;
                self.fs
                    .insert(&launch.name, BTreeMap::new(), ContainerState::Running);
                Err(RuntimeError::NameInUse(launch.name.clone()))
            }
            Some(RunFault::VanishAfterRun) => {
                self.fs.run(launch)?;
                self.fs.delete(&launch.name);
                Ok(())
            }
            Some(RunFault::StopAfterRun) => {
                self.fs.run(launch)?;
                self.fs.set_state(&launch.name, ContainerState::Stopped);
                Ok(())
            }
            Some(RunFault::TimedOutAfterCreate) => {
                self.fs.run(launch)?;
                Err(RuntimeError::TimedOut("podman run".to_string()))
            }
        }
    }

    fn heartbeat(&self, id: &str) -> Result<Heartbeat, RuntimeError> {
        self.note(FakeOp::Heartbeat, id);
        self.check_heartbeat(id);
        if self.beats_panic.load(Ordering::SeqCst) {
            self.sabotaged.fetch_add(1, Ordering::SeqCst);
            panic!("injected heartbeat panic");
        }
        if self.beats_gone.load(Ordering::SeqCst) {
            self.sabotaged.fetch_add(1, Ordering::SeqCst);
            return Ok(Heartbeat::Gone);
        }
        self.fs.heartbeat(id)
    }

    fn remove(&self, id: &str, grace: Duration) -> Result<(), RuntimeError> {
        self.note(FakeOp::Remove, id);
        self.check_removal(id);
        if self.remove_lies.load(Ordering::SeqCst) {
            return Ok(());
        }
        let result = self.fs.remove(id, grace);
        if self.blind_after_remove.load(Ordering::SeqCst) {
            self.fs.fail_next(FakeOp::Inspect, FOREVER);
            self.fs.fail_next(FakeOp::List, FOREVER);
        }
        if self.fail_after_removing.load(Ordering::SeqCst) {
            return Err(RuntimeError::Failed {
                command: "remove".to_string(),
                stderr: "removed by someone else meanwhile".to_string(),
            });
        }
        result
    }
}

impl HealthProbe for Spy {
    fn probe(&self, endpoint: SocketAddr, model: &ModelKey) -> Readiness {
        self.note(FakeOp::Probe, &endpoint.to_string());
        locked(&self.probed).push(model.clone());
        let hook = locked(&self.probe_hook).take();
        if let Some(hook) = hook {
            let answer = self.fs.probe(endpoint, model);
            hook(&self.fs);
            return answer;
        }
        self.fs.probe(endpoint, model)
    }
}

pub(crate) struct Stoppable {
    pub(crate) inner: Arc<dyn Timer>,
    pub(crate) stop: Arc<AtomicBool>,
}

impl Timer for Stoppable {
    fn elapsed(&self) -> Duration {
        self.inner.elapsed()
    }

    fn pause(&self, duration: Duration) {
        assert!(!self.stop.load(Ordering::SeqCst), "test world torn down");
        self.inner.pause(duration);
    }
}

pub(crate) struct World {
    #[allow(dead_code)]
    pub(crate) root: PathBuf,
    pub(crate) locks: PathBuf,
    pub(crate) spy: Arc<Spy>,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    pub(crate) idle: Arc<Mutex<Vec<File>>>,
    pub(crate) forks: Mutex<Vec<libc::pid_t>>,
    pub(crate) children: Mutex<Vec<Child>>,
}

impl World {
    pub(crate) fn new(root: &Path) -> Arc<Self> {
        let locks = root.join("locks");
        fs::create_dir_all(&locks).expect("lock directory");
        fs::set_permissions(&locks, fs::Permissions::from_mode(0o700)).expect("lock mode");
        Arc::new(Self {
            root: root.to_path_buf(),
            locks,
            spy: Spy::open(&root.join("fake")),
            stop: Arc::new(AtomicBool::new(false)),
            threads: Arc::default(),
            idle: Arc::default(),
            forks: Mutex::default(),
            children: Mutex::default(),
        })
    }

    pub(crate) fn teardown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        for pid in locked(&self.forks).drain(..) {
            reap(pid);
        }
        for mut child in locked(&self.children).drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        for op in ALL_OPS {
            self.spy.fs.resume(op);
        }
        let deadline = Instant::now() + TEARDOWN_LIMIT;
        while Instant::now() < deadline
            && locked(&self.threads)
                .iter()
                .any(|handle| !handle.is_finished())
        {
            thread::sleep(CHECK_EVERY);
        }
        for file in locked(&self.idle).drain(..) {
            let _ = fs4::FileExt::unlock(&file);
        }
    }

    pub(crate) fn fs(&self) -> &FsRuntime {
        &self.spy.fs
    }

    pub(crate) fn domain(&self) -> LockDomain {
        let domain = LockDomain::open(&self.locks).expect("open lock domain");
        self.spy.domain.get_or_init(|| domain.dir().to_path_buf());
        domain
    }

    pub(crate) fn real_timer(&self) -> Arc<dyn Timer> {
        self.stoppable(Arc::new(MonotonicTimer::new()))
    }

    pub(crate) fn stoppable(&self, inner: Arc<dyn Timer>) -> Arc<dyn Timer> {
        Arc::new(Stoppable {
            inner,
            stop: Arc::clone(&self.stop),
        })
    }

    pub(crate) fn leaser_over(
        &self,
        spy: Arc<Spy>,
        config: LifecycleConfig,
        watchdog: Arc<dyn WatchdogSpawner>,
        timer: Arc<dyn Timer>,
    ) -> ModelLeaser {
        ModelLeaser::new(self.domain(), config, spy.clone(), spy, watchdog, timer)
            .expect("construct leaser")
    }

    pub(crate) fn leaser_with(
        &self,
        config: LifecycleConfig,
        watchdog: Arc<dyn WatchdogSpawner>,
        timer: Arc<dyn Timer>,
    ) -> ModelLeaser {
        self.leaser_over(Arc::clone(&self.spy), config, watchdog, timer)
    }

    pub(crate) fn quiet(&self) -> ModelLeaser {
        self.quiet_with(config())
    }

    pub(crate) fn quiet_with(&self, config: LifecycleConfig) -> ModelLeaser {
        self.leaser_with(config, self.idle_spawner(), self.real_timer())
    }

    pub(crate) fn live(&self) -> (ModelLeaser, Arc<ThreadSpawner>) {
        let spawner = self.thread_spawner();
        let leaser = self.leaser_with(config(), spawner.clone(), self.real_timer());
        (leaser, spawner)
    }

    pub(crate) fn idle_spawner(&self) -> Arc<IdleSpawner> {
        Arc::new(IdleSpawner {
            held: Arc::clone(&self.idle),
        })
    }

    pub(crate) fn thread_spawner(&self) -> Arc<ThreadSpawner> {
        Arc::new(ThreadSpawner {
            spy: Arc::clone(&self.spy),
            stop: Arc::clone(&self.stop),
            threads: Arc::clone(&self.threads),
            requests: Mutex::default(),
        })
    }

    pub(crate) fn path(&self, key: &ModelKey, extension: &str) -> PathBuf {
        self.locks
            .join(format!("{}.{extension}", key.container_name()))
    }

    pub(crate) fn container(&self, key: &ModelKey) -> Option<ContainerRecord> {
        self.fs().container(&key.container_name())
    }

    pub(crate) fn id_of(&self, key: &ModelKey) -> String {
        self.container(key).expect("container exists").id
    }

    pub(crate) fn assert_no_record(&self, key: &ModelKey) {
        assert!(
            !self.path(key, "removing").exists(),
            "removal record of {} still present",
            key.as_str()
        );
    }
}

pub(crate) fn becomes_shareable(path: &Path) -> bool {
    let file = open_lock(path);
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match fs4::FileExt::try_lock_shared(&file) {
            Ok(()) => {
                fs4::FileExt::unlock(&file).expect("unlock probe");
                return true;
            }
            Err(fs4::TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(CHECK_EVERY);
            }
            Err(fs4::TryLockError::WouldBlock) => return false,
            Err(fs4::TryLockError::Error(error)) => panic!("lock probe failed: {error}"),
        }
    }
}

pub(crate) fn reap(pid: libc::pid_t) {
    let mut status = 0;
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, &mut status, 0);
    }
}

pub(crate) struct IdleSpawner {
    pub(crate) held: Arc<Mutex<Vec<File>>>,
}

impl WatchdogSpawner for IdleSpawner {
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
        let path = request
            .lock_dir
            .join(format!("{}.watchdog", request.model.container_name()));
        let file = open_lock(&path);
        if fs4::FileExt::try_lock(&file).is_ok() {
            locked(&self.held).push(file);
        }
        Ok(())
    }
}

pub(crate) struct ThreadSpawner {
    pub(crate) spy: Arc<Spy>,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    pub(crate) requests: Mutex<Vec<WatchdogRequest>>,
}

pub(crate) enum Report {
    Ready,
    Ended(Result<WatchdogExit, LifecycleError>),
}

impl WatchdogSpawner for ThreadSpawner {
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
        locked(&self.requests).push(request.clone());
        let (sender, reports) = mpsc::channel();
        let spy = Arc::clone(&self.spy);
        let timer = Stoppable {
            inner: Arc::new(MonotonicTimer::new()),
            stop: Arc::clone(&self.stop),
        };
        let owned = request.clone();
        let handle = thread::spawn(move || {
            let ready = sender.clone();
            let result = run_watchdog(&owned, &*spy, &timer, &mut || {
                let _ = ready.send(Report::Ready);
            });
            let _ = sender.send(Report::Ended(result));
        });
        locked(&self.threads).push(handle);
        match reports.recv_timeout(WAIT_LIMIT) {
            Ok(Report::Ready) | Ok(Report::Ended(Ok(WatchdogExit::AlreadyRunning))) => Ok(()),
            Ok(Report::Ended(result)) => Err(LifecycleError::WatchdogUnavailable(format!(
                "ended before ready: {result:?}"
            ))),
            Err(error) => Err(LifecycleError::WatchdogUnavailable(error.to_string())),
        }
    }
}

pub(crate) struct Teardown {
    pub(crate) world: Arc<World>,
    pub(crate) _root: tempfile::TempDir,
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.world.teardown();
    }
}

pub(crate) fn scenario_within(limit: Duration, body: impl FnOnce(Arc<World>) + Send + 'static) {
    let root = tempfile::tempdir().expect("temporary directory");
    let world = World::new(root.path());
    let _teardown = Teardown {
        world: Arc::clone(&world),
        _root: root,
    };
    let name = thread::current().name().unwrap_or("scenario").to_string();
    let (sender, done) = mpsc::channel();
    let handle = thread::Builder::new()
        .name(name.clone())
        .spawn(move || {
            body(Arc::clone(&world));
            world.spy.assert_no_violations();
            let _ = sender.send(());
        })
        .expect("scenario thread");
    match done.recv_timeout(limit) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("{name} exceeded its deadline of {limit:?}"),
        Err(RecvTimeoutError::Disconnected) => {
            if let Err(payload) = handle.join() {
                panic::resume_unwind(payload);
            }
        }
    }
}

pub(crate) fn scenario(body: impl FnOnce(Arc<World>) + Send + 'static) {
    scenario_within(TEST_LIMIT, body);
}

pub(crate) fn config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_ttl: Duration::from_secs(600),
        heartbeat_interval: Duration::from_millis(100),
        stop_grace: Duration::from_secs(1),
        startup_timeout: Duration::from_secs(60),
        lock_timeout: Duration::from_secs(60),
        poll_interval: Duration::from_millis(20),
        watchdog_start_timeout: Duration::from_secs(20),
    }
}

pub(crate) fn key(name: &str) -> ModelKey {
    ModelKey::parse(name).expect("valid model name")
}

pub(crate) fn spec(name: &str) -> ModelSpec {
    ModelSpec {
        model: key(name),
        image: "localhost/nanna-lifecycle-test:1".to_string(),
        command: vec!["serve".to_string()],
        port: 8080,
        env: BTreeMap::new(),
        volumes: Vec::new(),
        devices: Vec::new(),
    }
}

pub(crate) fn open_lock(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .expect("open lock file")
}

pub(crate) fn is_free(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }
    let file = open_lock(path);
    match fs4::FileExt::try_lock(&file) {
        Ok(()) => {
            fs4::FileExt::unlock(&file).expect("unlock probe");
            true
        }
        Err(fs4::TryLockError::WouldBlock) => false,
        Err(fs4::TryLockError::Error(error)) => panic!("lock probe failed: {error}"),
    }
}

pub(crate) fn acquire(leaser: &ModelLeaser, spec: &ModelSpec) -> ModelLease {
    leaser.acquire(spec).expect("acquire")
}

pub(crate) fn release(lease: ModelLease) -> Released {
    lease.release().expect("release")
}

pub(crate) fn discard<T>(held: T) {
    drop(held);
}

pub(crate) fn assert_events_alternate(events: &[FakeEvent]) {
    let mut alive: BTreeMap<&str, &str> = BTreeMap::new();
    for event in events {
        match event.kind {
            FakeEventKind::Ran => {
                let earlier = alive.insert(&event.name, &event.id);
                assert_eq!(earlier, None, "second container for {}", event.name);
            }
            FakeEventKind::Removed => {
                assert_eq!(
                    alive.remove(event.name.as_str()),
                    Some(event.id.as_str()),
                    "removal of a container that was not live"
                );
            }
            FakeEventKind::Beat => {
                assert_eq!(
                    alive.get(event.name.as_str()),
                    Some(&event.id.as_str()),
                    "beat for a dead container"
                );
            }
            FakeEventKind::Expired => panic!("unexpected expiry of {}", event.name),
        }
    }
}
