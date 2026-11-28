#![cfg(unix)]

use harness::model_lifecycle::fake::{FakeEvent, FakeEventKind, FakeOp, FsRuntime};
use harness::model_lifecycle::{
    run_watchdog, ContainerRecord, ContainerState, HealthProbe, Heartbeat, Launch, LifecycleConfig,
    LifecycleError, LockDomain, ModelKey, ModelLease, ModelLeaser, ModelRuntime, ModelSpec,
    MonotonicTimer, NamedVolume, Readiness, Released, RuntimeError, Timer, WatchdogExit,
    WatchdogRequest, WatchdogSpawner, DOMAIN_LABEL, MANAGED_LABEL, MODEL_LABEL, SPEC_LABEL,
};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, TestRunner};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Barrier, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TEST_LIMIT: Duration = Duration::from_secs(150);
const PROPERTY_LIMIT: Duration = Duration::from_secs(400);
const WAIT_LIMIT: Duration = Duration::from_secs(40);
const TEARDOWN_LIMIT: Duration = Duration::from_secs(5);
const STAYS_BLOCKED: Duration = Duration::from_millis(400);
const CHECK_EVERY: Duration = Duration::from_millis(5);
const MANUAL_REAL_STEP: Duration = Duration::from_micros(200);
const MANUAL_READ_STEP: Duration = Duration::from_millis(25);
const FD_SCAN_LIMIT: libc::c_int = 4096;
const FOREVER: u32 = u32::MAX;
const ALL_OPS: [FakeOp; 7] = [
    FakeOp::StoreIdentity,
    FakeOp::Inspect,
    FakeOp::List,
    FakeOp::Run,
    FakeOp::Heartbeat,
    FakeOp::Remove,
    FakeOp::Probe,
];
const MUTATIONS: [FakeOp; 3] = [FakeOp::Run, FakeOp::Remove, FakeOp::Heartbeat];

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        thread::sleep(CHECK_EVERY);
    }
}

struct Pending<T> {
    done: Receiver<thread::Result<T>>,
}

impl<T: Send + 'static> Pending<T> {
    fn start(work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (sender, done) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(panic::catch_unwind(AssertUnwindSafe(work)));
        });
        Self { done }
    }

    fn assert_blocked(&self, what: &str) {
        match self.done.recv_timeout(STAYS_BLOCKED) {
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("{what}: worker vanished"),
            Ok(Ok(_)) => panic!("{what}: returned although it had to wait"),
            Ok(Err(payload)) => panic::resume_unwind(payload),
        }
    }

    fn finish(self, what: &str) -> T {
        match self.done.recv_timeout(WAIT_LIMIT) {
            Ok(Ok(value)) => value,
            Ok(Err(payload)) => panic::resume_unwind(payload),
            Err(error) => panic!("{what}: did not return: {error}"),
        }
    }
}

type ProbeHook = Box<dyn FnOnce(&FsRuntime) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunFault {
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
struct Call {
    op: FakeOp,
    arg: String,
}

struct Spy {
    fs: FsRuntime,
    calls: Mutex<Vec<Call>>,
    run_fault: Mutex<Option<RunFault>>,
    remove_lies: AtomicBool,
    blind_after_remove: AtomicBool,
    fail_after_removing: AtomicBool,
    beats_gone: AtomicBool,
    beats_panic: AtomicBool,
    sabotaged: AtomicUsize,
    probe_hook: Mutex<Option<ProbeHook>>,
    probed: Mutex<Vec<ModelKey>>,
    domain: OnceLock<PathBuf>,
    violations: Mutex<Vec<String>>,
}

impl Spy {
    fn open(dir: &Path) -> Arc<Self> {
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

    fn target(&self, id: &str) -> Option<ContainerRecord> {
        self.fs
            .containers()
            .into_iter()
            .find(|record| record.id == id)
    }

    fn violation(&self, what: String) {
        locked(&self.violations).push(what);
    }

    fn assert_no_violations(&self) {
        let violations = locked(&self.violations).clone();
        assert!(violations.is_empty(), "{violations:#?}");
    }

    fn check_ownership(&self, what: &str, record: &ContainerRecord, locks: &Path) {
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

    fn check_removal(&self, id: &str) {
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

    fn check_heartbeat(&self, id: &str) {
        let Some(locks) = self.domain.get() else {
            return;
        };
        if let Some(record) = self.target(id) {
            self.check_ownership("heartbeat", &record, locks);
        }
    }

    fn note(&self, op: FakeOp, arg: &str) {
        locked(&self.calls).push(Call {
            op,
            arg: arg.to_string(),
        });
    }

    fn calls(&self) -> Vec<Call> {
        locked(&self.calls).clone()
    }

    fn count(&self, op: FakeOp) -> usize {
        locked(&self.calls)
            .iter()
            .filter(|call| call.op == op)
            .count()
    }

    fn count_for(&self, op: FakeOp, arg: &str) -> usize {
        locked(&self.calls)
            .iter()
            .filter(|call| call.op == op && call.arg == arg)
            .count()
    }

    fn mutations(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| MUTATIONS.contains(&call.op))
            .collect()
    }

    fn forget(&self) {
        locked(&self.calls).clear();
    }

    fn position(&self, op: FakeOp) -> Option<usize> {
        self.calls().iter().position(|call| call.op == op)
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

struct Stoppable {
    inner: Arc<dyn Timer>,
    stop: Arc<AtomicBool>,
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

#[derive(Default)]
struct ManualTimer {
    nanos: AtomicU64,
}

impl ManualTimer {
    fn advance(&self, duration: Duration) -> Duration {
        let step = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(
            self.nanos
                .fetch_add(step, Ordering::SeqCst)
                .saturating_add(step),
        )
    }
}

impl Timer for ManualTimer {
    fn elapsed(&self) -> Duration {
        self.advance(MANUAL_READ_STEP)
    }

    fn pause(&self, duration: Duration) {
        self.advance(duration);
        thread::sleep(MANUAL_REAL_STEP);
    }
}

struct World {
    root: PathBuf,
    locks: PathBuf,
    spy: Arc<Spy>,
    stop: Arc<AtomicBool>,
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    idle: Arc<Mutex<Vec<File>>>,
    forks: Mutex<Vec<libc::pid_t>>,
    children: Mutex<Vec<Child>>,
}

impl World {
    fn new(root: &Path) -> Arc<Self> {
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

    fn teardown(&self) {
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

    fn fs(&self) -> &FsRuntime {
        &self.spy.fs
    }

    fn domain(&self) -> LockDomain {
        let domain = LockDomain::open(&self.locks).expect("open lock domain");
        self.spy.domain.get_or_init(|| domain.dir().to_path_buf());
        domain
    }

    fn real_timer(&self) -> Arc<dyn Timer> {
        self.stoppable(Arc::new(MonotonicTimer::new()))
    }

    fn stoppable(&self, inner: Arc<dyn Timer>) -> Arc<dyn Timer> {
        Arc::new(Stoppable {
            inner,
            stop: Arc::clone(&self.stop),
        })
    }

    fn leaser_over(
        &self,
        spy: Arc<Spy>,
        config: LifecycleConfig,
        watchdog: Arc<dyn WatchdogSpawner>,
        timer: Arc<dyn Timer>,
    ) -> ModelLeaser {
        ModelLeaser::new(self.domain(), config, spy.clone(), spy, watchdog, timer)
            .expect("construct leaser")
    }

    fn leaser_with(
        &self,
        config: LifecycleConfig,
        watchdog: Arc<dyn WatchdogSpawner>,
        timer: Arc<dyn Timer>,
    ) -> ModelLeaser {
        self.leaser_over(Arc::clone(&self.spy), config, watchdog, timer)
    }

    fn quiet(&self) -> ModelLeaser {
        self.quiet_with(config())
    }

    fn quiet_with(&self, config: LifecycleConfig) -> ModelLeaser {
        self.leaser_with(config, self.idle_spawner(), self.real_timer())
    }

    fn live(&self) -> (ModelLeaser, Arc<ThreadSpawner>) {
        let spawner = self.thread_spawner();
        let leaser = self.leaser_with(config(), spawner.clone(), self.real_timer());
        (leaser, spawner)
    }

    fn idle_spawner(&self) -> Arc<IdleSpawner> {
        Arc::new(IdleSpawner {
            held: Arc::clone(&self.idle),
        })
    }

    fn thread_spawner(&self) -> Arc<ThreadSpawner> {
        Arc::new(ThreadSpawner {
            spy: Arc::clone(&self.spy),
            stop: Arc::clone(&self.stop),
            threads: Arc::clone(&self.threads),
            requests: Mutex::default(),
        })
    }

    fn path(&self, key: &ModelKey, extension: &str) -> PathBuf {
        self.locks
            .join(format!("{}.{extension}", key.container_name()))
    }

    fn container(&self, key: &ModelKey) -> Option<ContainerRecord> {
        self.fs().container(&key.container_name())
    }

    fn id_of(&self, key: &ModelKey) -> String {
        self.container(key).expect("container exists").id
    }

    fn assert_unheld(&self, key: &ModelKey) {
        assert!(
            is_free(&self.path(key, "lease")),
            "a lease on {} is still held",
            key.as_str()
        );
    }

    fn assert_held(&self, key: &ModelKey) {
        assert!(
            !is_free(&self.path(key, "lease")),
            "no lease on {} is held",
            key.as_str()
        );
    }

    fn assert_record(&self, key: &ModelKey, id: &str) {
        let record = fs::read_to_string(self.path(key, "removing")).expect("removal record");
        assert!(record.contains(id), "record {record:?} does not name {id}");
    }

    fn assert_no_record(&self, key: &ModelKey) {
        assert!(
            !self.path(key, "removing").exists(),
            "removal record of {} still present",
            key.as_str()
        );
    }

    fn labels(&self, spec: &ModelSpec) -> BTreeMap<String, String> {
        Launch::plan(&self.domain(), spec, &config())
            .expect("plan launch")
            .labels
    }

    fn plant(&self, spec: &ModelSpec, state: ContainerState) -> String {
        self.fs()
            .insert(&spec.model.container_name(), self.labels(spec), state)
    }

    fn request(&self, key: &ModelKey, config: LifecycleConfig) -> WatchdogRequest {
        WatchdogRequest {
            lock_dir: self.domain().dir().to_path_buf(),
            model: key.clone(),
            config,
        }
    }

    fn watch(&self, request: WatchdogRequest) -> Dog {
        let spy = Arc::clone(&self.spy);
        let timer = self.real_timer();
        let readies = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&readies);
        let (sender, done) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                run_watchdog(&request, &*spy, &*timer, &mut || {
                    counted.fetch_add(1, Ordering::SeqCst);
                })
            }));
            let _ = sender.send(result);
        });
        locked(&self.threads).push(handle);
        Dog {
            done: Pending { done },
            readies,
        }
    }

    fn fork_holder(&self, inherited: &Path) -> libc::pid_t {
        let keep = descriptors_on(inherited);
        assert!(!keep.is_empty(), "no descriptor is open on {inherited:?}");
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            for fd in 3..FD_SCAN_LIMIT {
                if !keep.contains(&fd) {
                    unsafe {
                        libc::close(fd);
                    }
                }
            }
            unsafe {
                libc::alarm(120);
                libc::pause();
                libc::_exit(0);
            }
        }
        assert!(pid > 0, "fork failed");
        locked(&self.forks).push(pid);
        pid
    }
}

fn descriptors_on(path: &Path) -> Vec<libc::c_int> {
    let target = fs::canonicalize(path).expect("open path");
    fs::read_dir("/proc/self/fd")
        .expect("descriptor table")
        .filter_map(Result::ok)
        .filter(|entry| fs::read_link(entry.path()).is_ok_and(|link| link == target))
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

fn becomes_shareable(path: &Path) -> bool {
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

fn reap(pid: libc::pid_t) {
    let mut status = 0;
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, &mut status, 0);
    }
}

struct Dog {
    done: Pending<Result<WatchdogExit, LifecycleError>>,
    readies: Arc<AtomicUsize>,
}

impl Dog {
    fn assert_running(&self) {
        match self.done.done.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("watchdog thread vanished"),
            Ok(Ok(result)) => panic!("watchdog returned early: {result:?}"),
            Ok(Err(payload)) => panic::resume_unwind(payload),
        }
    }

    fn running_until(&self, what: &str, mut condition: impl FnMut() -> bool) {
        eventually(what, || {
            self.assert_running();
            condition()
        });
    }

    fn assert_finished(self) {
        let result = self.done.finish("watchdog");
        assert!(
            matches!(result, Ok(WatchdogExit::Finished)),
            "watchdog ended with {result:?}"
        );
    }
}

struct IdleSpawner {
    held: Arc<Mutex<Vec<File>>>,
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

struct ThreadSpawner {
    spy: Arc<Spy>,
    stop: Arc<AtomicBool>,
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    requests: Mutex<Vec<WatchdogRequest>>,
}

impl ThreadSpawner {
    fn spawned(&self) -> usize {
        locked(&self.requests).len()
    }
}

enum Report {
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

#[derive(Default)]
struct NoopSpawner {
    calls: AtomicUsize,
}

impl WatchdogSpawner for NoopSpawner {
    fn spawn(&self, _request: &WatchdogRequest) -> Result<(), LifecycleError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum SpawnFailure {
    Unavailable,
    Io,
}

struct FailingSpawner(SpawnFailure);

impl WatchdogSpawner for FailingSpawner {
    fn spawn(&self, _request: &WatchdogRequest) -> Result<(), LifecycleError> {
        Err(match self.0 {
            SpawnFailure::Unavailable => {
                LifecycleError::WatchdogUnavailable("injected".to_string())
            }
            SpawnFailure::Io => LifecycleError::Io(std::io::Error::other("injected")),
        })
    }
}

struct Teardown {
    world: Arc<World>,
    _root: tempfile::TempDir,
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.world.teardown();
    }
}

fn scenario_within(limit: Duration, body: impl FnOnce(Arc<World>) + Send + 'static) {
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

fn scenario(body: impl FnOnce(Arc<World>) + Send + 'static) {
    scenario_within(TEST_LIMIT, body);
}

fn assert_heartbeats_stopped(world: &World) {
    thread::sleep(STAYS_BLOCKED);
    let beats = world.spy.count(FakeOp::Heartbeat);
    thread::sleep(STAYS_BLOCKED * 2);
    assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
}

fn slow_beat_config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_ttl: Duration::from_secs(4),
        heartbeat_interval: Duration::from_secs(1),
        ..config()
    }
}

fn config() -> LifecycleConfig {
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

fn virtual_config() -> LifecycleConfig {
    LifecycleConfig {
        startup_timeout: Duration::from_secs(30),
        lock_timeout: Duration::from_secs(30),
        poll_interval: Duration::from_secs(1),
        ..config()
    }
}

fn silent_config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_interval: Duration::from_secs(150),
        ..config()
    }
}

fn key(name: &str) -> ModelKey {
    ModelKey::parse(name).expect("valid model name")
}

fn spec(name: &str) -> ModelSpec {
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

fn volume(name: &str, target: &str) -> NamedVolume {
    NamedVolume {
        name: name.to_string(),
        target: target.to_string(),
        read_only: false,
    }
}

fn open_lock(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .expect("open lock file")
}

fn is_free(path: &Path) -> bool {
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

struct Held(File);

impl Held {
    fn exclusive(path: &Path) -> Self {
        let file = open_lock(path);
        eventually("the test takes an exclusive lock", || {
            fs4::FileExt::try_lock(&file).is_ok()
        });
        Self(file)
    }

    fn shared(path: &Path) -> Self {
        let file = open_lock(path);
        eventually("the test takes a shared lock", || {
            fs4::FileExt::try_lock_shared(&file).is_ok()
        });
        Self(file)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.0);
    }
}

fn acquire(leaser: &ModelLeaser, spec: &ModelSpec) -> ModelLease {
    leaser.acquire(spec).expect("acquire")
}

fn release(lease: ModelLease) -> Released {
    lease.release().expect("release")
}

fn discard<T>(held: T) {
    drop(held);
}

fn assert_events_alternate(events: &[FakeEvent]) {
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

fn events_of(fs: &FsRuntime, kind: FakeEventKind) -> Vec<FakeEvent> {
    fs.events()
        .into_iter()
        .filter(|event| event.kind == kind)
        .collect()
}

fn raw_launch(name: &str, domain: &str, ttl: Duration) -> Launch {
    Launch {
        name: name.to_string(),
        image: "image".to_string(),
        labels: BTreeMap::from([(DOMAIN_LABEL.to_string(), domain.to_string())]),
        port: 8080,
        env: BTreeMap::new(),
        volumes: Vec::new(),
        devices: Vec::new(),
        command: vec!["serve".to_string()],
        heartbeat_ttl: ttl,
        stop_grace: Duration::from_secs(1),
    }
}

#[test]
fn fake_runtime_controls_edit_stored_containers() {
    scenario(|world| {
        let fs = world.fs();
        assert!(fs.containers().is_empty());
        let labels = BTreeMap::from([("a".to_string(), "b".to_string())]);
        let first = fs.insert("one", labels.clone(), ContainerState::Running);
        let second = fs.insert("two", BTreeMap::new(), ContainerState::Stopped);
        assert_ne!(first, second);
        assert_eq!(fs.containers().len(), 2);
        let one = fs.container("one").expect("one");
        assert_eq!(one.id, first);
        assert_eq!(one.labels, labels);
        assert!(one.endpoint.is_some());
        assert_eq!(fs.container("two").expect("two").endpoint, None);
        fs.unpublish("one");
        assert_eq!(fs.container("one").expect("one").endpoint, None);
        fs.set_state("two", ContainerState::Paused);
        assert_eq!(
            fs.container("two").expect("two").state,
            ContainerState::Paused
        );
        fs.set_state("two", ContainerState::Unknown("odd".to_string()));
        assert_eq!(
            fs.container("two").expect("two").state,
            ContainerState::Unknown("odd".to_string())
        );
        fs.delete("one");
        assert_eq!(fs.container("one"), None);
        assert!(fs.events().is_empty());
    });
}

#[test]
fn fake_runtime_records_run_beat_expiry_and_removal() {
    scenario(|world| {
        let fs = world.fs();
        let launch = raw_launch("one", "domain", Duration::from_secs(600));
        fs.run(&launch).expect("run");
        assert!(matches!(fs.run(&launch), Err(RuntimeError::NameInUse(_))));
        let id = fs.container("one").expect("one").id;
        assert_eq!(fs.list("domain").expect("list"), vec!["one".to_string()]);
        assert!(fs.list("other").expect("list").is_empty());
        assert_eq!(fs.heartbeat(&id).expect("beat"), Heartbeat::Alive);
        fs.expire("one");
        assert_eq!(fs.heartbeat(&id).expect("beat"), Heartbeat::Expired);
        fs.remove(&id, Duration::from_secs(1)).expect("remove");
        assert_eq!(fs.heartbeat(&id).expect("beat"), Heartbeat::Gone);
        let kinds: Vec<FakeEventKind> = fs.events().iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            vec![
                FakeEventKind::Ran,
                FakeEventKind::Beat,
                FakeEventKind::Removed
            ]
        );
    });
}

#[test]
fn fake_runtime_injects_failures_and_store_identity() {
    scenario(|world| {
        let fs = world.fs();
        fs.set_store_identity("store-x");
        fs.fail_next(FakeOp::StoreIdentity, 2);
        assert!(fs.store_identity().is_err());
        assert!(fs.store_identity().is_err());
        assert_eq!(fs.store_identity().expect("identity"), "store-x");
        fs.fail_next(FakeOp::Inspect, FOREVER);
        assert!(fs.inspect("one").is_err());
        fs.fail_next(FakeOp::Inspect, 0);
        assert_eq!(fs.inspect("one").expect("inspect"), None);
    });
}

#[test]
fn fake_runtime_pauses_resumes_and_reports_waiters() {
    scenario(|world| {
        let fs = world.fs().clone();
        fs.pause(FakeOp::List);
        let other = fs.clone();
        let blocked = Pending::start(move || other.list("domain").expect("list"));
        eventually("the list call waits", || {
            fs.waiting(FakeOp::List) == vec![std::process::id()]
        });
        assert!(fs.waiting(FakeOp::Run).is_empty());
        blocked.assert_blocked("paused list");
        fs.resume(FakeOp::List);
        assert!(blocked.finish("resumed list").is_empty());
        assert!(fs.waiting(FakeOp::List).is_empty());
    });
}

#[test]
fn fake_runtime_probe_answers_from_readiness_and_endpoints() {
    scenario(|world| {
        let fs = world.fs();
        let model = key("probed");
        fs.insert("one", BTreeMap::new(), ContainerState::Running);
        let endpoint = fs
            .container("one")
            .and_then(|record| record.endpoint)
            .expect("endpoint");
        assert_eq!(fs.probe(endpoint, &model), Readiness::Ready);
        for readiness in [
            Readiness::NotReady("loading".to_string()),
            Readiness::ModelMissing,
            Readiness::Ready,
        ] {
            fs.set_readiness(readiness.clone());
            assert_eq!(fs.probe(endpoint, &model), readiness);
        }
        let silent = SocketAddr::from(([127, 0, 0, 1], 1));
        assert!(matches!(fs.probe(silent, &model), Readiness::NotReady(_)));
        fs.set_state("one", ContainerState::Stopped);
        assert!(matches!(fs.probe(endpoint, &model), Readiness::NotReady(_)));
        fs.set_state("one", ContainerState::Running);
        fs.unpublish("one");
        assert!(matches!(fs.probe(endpoint, &model), Readiness::NotReady(_)));
    });
}

#[test]
fn c8_leases_of_one_key_share_one_container() {
    scenario(|world| {
        let (first, _) = world.live();
        let (second, _) = world.live();
        let spec = spec("shared");
        let a = acquire(&first, &spec);
        let b = acquire(&second, &spec);
        let c = acquire(&first, &spec);
        for lease in [&b, &c] {
            assert_eq!(lease.container_id(), a.container_id());
            assert_eq!(lease.endpoint(), a.endpoint());
        }
        assert_eq!(world.fs().containers().len(), 1);
        assert_eq!(events_of(world.fs(), FakeEventKind::Ran).len(), 1);
        assert_eq!(release(b), Released::StillHeld);
        assert_eq!(release(a), Released::StillHeld);
        assert!(world.container(&spec.model).is_some());
        assert!(matches!(
            release(c),
            Released::Stopped | Released::AlreadyAbsent
        ));
        assert!(world.fs().containers().is_empty());
    });
}

#[test]
fn c8_different_keys_get_different_containers() {
    scenario(|world| {
        let leaser = world.quiet();
        let a = acquire(&leaser, &spec("alpha"));
        let b = acquire(&leaser, &spec("beta"));
        assert_ne!(a.container_id(), b.container_id());
        assert_ne!(a.endpoint(), b.endpoint());
        assert_eq!(world.fs().containers().len(), 2);
        assert_eq!(release(a), Released::Stopped);
        assert_eq!(world.id_of(&key("beta")), b.container_id());
        assert_eq!(release(b), Released::Stopped);
    });
}

#[test]
fn c8_simultaneous_first_acquires_run_once() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("together");
        let barrier = Barrier::new(8);
        let leases: Vec<ModelLease> = thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        acquire(&leaser, &spec)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("worker"))
                .collect()
        });
        let ids: BTreeSet<&str> = leases.iter().map(ModelLease::container_id).collect();
        assert_eq!(ids.len(), 1);
        assert_eq!(events_of(world.fs(), FakeEventKind::Ran).len(), 1);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
    });
}

#[test]
fn c8_concurrent_acquire_release_never_duplicates_or_deadlocks() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let specs = [spec("left"), spec("right")];
        thread::scope(|scope| {
            for worker in 0..6 {
                let (leaser, specs, world) = (&leaser, &specs, &world);
                scope.spawn(move || {
                    for round in 0..6 {
                        let spec = &specs[(worker + round) % 2];
                        let lease = acquire(leaser, spec);
                        assert_eq!(world.id_of(&spec.model), lease.container_id());
                        if (worker + round) % 3 == 0 {
                            discard(lease);
                        } else {
                            release(lease);
                        }
                    }
                });
            }
        });
        eventually("all containers are removed", || {
            world.fs().containers().is_empty()
        });
        assert_events_alternate(&world.fs().events());
    });
}

#[test]
fn c8_calls_work_on_a_current_thread_runtime() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("current-thread");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let a = acquire(&leaser, &spec);
            let b = acquire(&leaser, &spec);
            assert_eq!(a.container_id(), b.container_id());
            assert_eq!(release(a), Released::StillHeld);
            release(b);
        });
        assert!(world.fs().containers().is_empty());
    });
}

#[test]
fn c19_undelivered_lease_of_a_dropped_spawn_blocking_handle_is_freed() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let leaser = Arc::new(leaser);
        let spec = spec("abandoned");
        let model = spec.model.clone();
        world.fs().pause(FakeOp::Probe);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let handle = tokio::task::spawn_blocking(move || leaser.acquire(&spec));
            eventually("the acquire reaches its probe", || {
                !world.fs().waiting(FakeOp::Probe).is_empty()
            });
            drop(handle);
            world.fs().resume(FakeOp::Probe);
        });
        drop(runtime);
        eventually("the abandoned container is removed", || {
            world.container(&model).is_none()
        });
        world.assert_unheld(&model);
    });
}

#[test]
fn c9_lease_reports_the_probed_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("identity");
        let lease = acquire(&leaser, &spec);
        let record = world.container(&spec.model).expect("container");
        assert_eq!(record.state, ContainerState::Running);
        assert_eq!(lease.container_id(), record.id);
        assert_eq!(Some(lease.endpoint()), record.endpoint);
        assert_eq!(lease.base_url(), format!("http://{}", lease.endpoint()));
        assert_eq!(lease.model(), &spec.model);
        assert!(!lease.is_lost());
        assert!(
            world
                .spy
                .count_for(FakeOp::Probe, &lease.endpoint().to_string())
                >= 1
        );
        assert!(locked(&world.spy.probed)
            .iter()
            .all(|model| *model == spec.model));
        let calls = world.spy.calls();
        let probe = calls
            .iter()
            .rposition(|call| call.op == FakeOp::Probe)
            .expect("probed");
        assert!(
            calls[probe..].iter().any(|call| call.op == FakeOp::Inspect),
            "no inspection after the last probe"
        );
    });
}

#[test]
fn c9_acquire_waits_until_the_probe_reports_ready() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("slow-start");
        world
            .fs()
            .set_readiness(Readiness::NotReady("loading".to_string()));
        let pending = Pending::start(move || leaser.acquire(&spec));
        eventually("several probes happen", || {
            world.spy.count(FakeOp::Probe) >= 3
        });
        pending.assert_blocked("acquire of an unready model");
        world.fs().set_readiness(Readiness::Ready);
        let lease = pending.finish("acquire").expect("ready model");
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.id_of(lease.model()), lease.container_id());
    });
}

#[test]
fn c9_running_container_without_endpoint_is_not_ready() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        let spec = spec("unpublished");
        world.plant(&spec, ContainerState::Running);
        world.fs().unpublish(&spec.model.container_name());
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Unhealthy { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 0);
        world.assert_unheld(&spec.model);
        assert!(world.container(&spec.model).is_none());
    });
}

#[test]
fn c9_adopted_container_replaced_during_the_probe_is_never_returned() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("swapped");
        let old = world.plant(&spec, ContainerState::Running);
        let labels = world.labels(&spec);
        let name = spec.model.container_name();
        *locked(&world.spy.probe_hook) = Some(Box::new(move |fs: &FsRuntime| {
            fs.delete(&name);
            fs.insert(&name, labels, ContainerState::Running);
        }));
        match leaser.acquire(&spec) {
            Ok(lease) => {
                assert_ne!(lease.container_id(), old);
                assert_eq!(lease.container_id(), world.id_of(&spec.model));
                let record = world.container(&spec.model).expect("container");
                assert_eq!(Some(lease.endpoint()), record.endpoint);
            }
            Err(_) => world.assert_unheld(&spec.model),
        }
        assert!(world.spy.count(FakeOp::Probe) >= 1);
    });
}

#[test]
fn c9_adopted_container_stopped_during_the_probe_is_never_returned() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("stopped-while-probed");
        let old = world.plant(&spec, ContainerState::Running);
        let name = spec.model.container_name();
        *locked(&world.spy.probe_hook) = Some(Box::new(move |fs: &FsRuntime| {
            fs.set_state(&name, ContainerState::Stopped);
        }));
        match leaser.acquire(&spec) {
            Ok(lease) => {
                assert_ne!(lease.container_id(), old);
                let record = world.container(&spec.model).expect("container");
                assert_eq!(record.id, lease.container_id());
                assert_eq!(record.state, ContainerState::Running);
            }
            Err(_) => world.assert_unheld(&spec.model),
        }
    });
}

fn foreign_labels(world: &World, spec: &ModelSpec) -> Vec<BTreeMap<String, String>> {
    let owned = world.labels(spec);
    let mut variants = vec![BTreeMap::new()];
    for label in [MANAGED_LABEL, DOMAIN_LABEL, MODEL_LABEL] {
        let mut missing = owned.clone();
        missing.remove(label);
        variants.push(missing);
        let mut altered = owned.clone();
        altered.insert(label.to_string(), "someone-else".to_string());
        variants.push(altered);
    }
    variants
}

#[test]
fn c10_acquire_refuses_a_foreign_container_and_leaves_it_alone() {
    scenario(|world| {
        let spec = spec("foreign");
        let name = spec.model.container_name();
        for labels in foreign_labels(&world, &spec) {
            for state in [ContainerState::Running, ContainerState::Stopped] {
                world.fs().delete(&name);
                world.fs().insert(&name, labels.clone(), state);
                let before = world.container(&spec.model);
                world.spy.forget();
                let (leaser, spawner) = world.live();
                let result = leaser.acquire(&spec);
                assert!(
                    matches!(&result, Err(LifecycleError::NotOwned { name: n }) if *n == name),
                    "{labels:?}: {result:?}"
                );
                assert!(spawner.spawned() <= 1);
                eventually("the watchdog exits", || {
                    is_free(&world.path(&spec.model, "watchdog"))
                });
                assert_eq!(world.container(&spec.model), before);
                assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
                world.assert_unheld(&spec.model);
            }
        }
    });
}

#[test]
fn c10_release_and_heartbeat_ignore_a_foreign_replacement() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("usurped");
        let name = spec.model.container_name();
        let lease = acquire(&leaser, &spec);
        world.fs().delete(&name);
        let foreign = world
            .fs()
            .insert(&name, BTreeMap::new(), ContainerState::Running);
        eventually("the lease notices", || lease.is_lost());
        assert_eq!(release(lease), Released::AlreadyAbsent);
        assert_eq!(world.id_of(&spec.model), foreign);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &foreign), 0);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &foreign), 0);
    });
}

#[test]
fn c10_watchdog_never_removes_or_heartbeats_a_foreign_container() {
    scenario(|world| {
        let spec = spec("bystander");
        let name = spec.model.container_name();
        let foreign = world
            .fs()
            .insert(&name, BTreeMap::new(), ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, config()));
        dog.running_until("the watchdog inspects repeatedly", || {
            world.spy.count(FakeOp::Inspect) >= 5
        });
        assert!(world.spy.mutations().is_empty());
        drop(holder);
        dog.assert_finished();
        assert_eq!(world.id_of(&spec.model), foreign);
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c11_owned_stopped_container_is_removed_and_replaced() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("stopped");
        let old = world.plant(&spec, ContainerState::Stopped);
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert!(world.spy.position(FakeOp::Remove) < world.spy.position(FakeOp::Run));
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c11_paused_or_unknown_state_fails_without_mutation() {
    scenario(|world| {
        let leaser = world.quiet();
        for (index, state) in [
            ContainerState::Paused,
            ContainerState::Unknown("weird".to_string()),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = spec(&format!("unusable-{index}"));
            world.plant(&spec, state.clone());
            let before = world.container(&spec.model);
            world.spy.forget();
            let result = leaser.acquire(&spec);
            assert!(
                matches!(
                    &result,
                    Err(LifecycleError::UnusableState { name, state: found })
                        if *name == spec.model.container_name() && *found == state
                ),
                "{result:?}"
            );
            assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
            assert_eq!(world.container(&spec.model), before);
            world.assert_unheld(&spec.model);
            world.assert_no_record(&spec.model);
        }
    });
}

#[test]
fn c11_name_in_use_leads_to_reinspection_and_adoption() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("raced");
        *locked(&world.spy.run_fault) = Some(RunFault::LoseRaceToOwned);
        let lease = acquire(&leaser, &spec);
        assert_eq!(lease.container_id(), world.id_of(&spec.model));
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
    });
}

#[test]
fn c11_name_in_use_by_a_foreign_container_fails_not_owned() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("raced-foreign");
        *locked(&world.spy.run_fault) = Some(RunFault::LoseRaceToForeign);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::NotOwned { .. })),
            "{result:?}"
        );
        assert!(world.container(&spec.model).is_some());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c11_persistent_name_in_use_fails_at_the_deadline() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let config = virtual_config();
        let leaser = world.leaser_with(
            config.clone(),
            world.idle_spawner(),
            world.stoppable(timer.clone()),
        );
        let spec = spec("squatted");
        *locked(&world.spy.run_fault) = Some(RunFault::NameAlwaysInUse);
        let result = leaser.acquire(&spec);
        assert!(result.is_err(), "{result:?}");
        assert!(timer.elapsed() >= config.startup_timeout);
        assert!(world.spy.count(FakeOp::Run) >= 2);
        assert!(world.spy.count(FakeOp::Inspect) >= 2);
        world.assert_unheld(&spec.model);
    });
}

fn exits_during_startup(world: Arc<World>, vanish: bool) {
    let leaser = world.quiet();
    let spec = spec("short-lived");
    let model = spec.model.clone();
    let name = model.container_name();
    world.fs().pause(FakeOp::Probe);
    let pending = Pending::start(move || leaser.acquire(&spec));
    eventually("the acquire reaches its probe", || {
        !world.fs().waiting(FakeOp::Probe).is_empty()
    });
    if vanish {
        world.fs().delete(&name);
    } else {
        world.fs().set_state(&name, ContainerState::Stopped);
    }
    world.fs().resume(FakeOp::Probe);
    let result = pending.finish("acquire");
    assert!(
        matches!(&result, Err(LifecycleError::Exited { name: n }) if *n == name),
        "{result:?}"
    );
    assert_eq!(world.spy.count(FakeOp::Run), 1);
    assert!(world.container(&model).is_none());
    world.assert_unheld(&model);
}

#[test]
fn c11_created_container_found_stopped_fails_exited_without_a_second_run() {
    scenario(|world| exits_during_startup(world, false));
}

#[test]
fn c11_created_container_found_gone_fails_exited_without_a_second_run() {
    scenario(|world| exits_during_startup(world, true));
}

#[test]
fn c11_created_container_replaced_by_another_id_does_not_run_again() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("replaced");
        let labels = world.labels(&spec);
        let name = spec.model.container_name();
        *locked(&world.spy.probe_hook) = Some(Box::new(move |fs: &FsRuntime| {
            fs.delete(&name);
            fs.insert(&name, labels, ContainerState::Running);
        }));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Exited { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c11_created_container_lost_right_after_run_fails_exited_without_a_second_run() {
    scenario(|world| {
        let leaser = world.quiet();
        for (index, fault) in [RunFault::VanishAfterRun, RunFault::StopAfterRun]
            .into_iter()
            .enumerate()
        {
            let spec = spec(&format!("stillborn-{index}"));
            *locked(&world.spy.run_fault) = Some(fault);
            world.spy.forget();
            let result = leaser.acquire(&spec);
            assert!(
                matches!(
                    &result,
                    Err(LifecycleError::Exited { name })
                        if *name == spec.model.container_name()
                ),
                "{fault:?}: {result:?}"
            );
            assert_eq!(world.spy.count(FakeOp::Run), 1, "{fault:?}");
            assert!(world.container(&spec.model).is_none());
            world.assert_unheld(&spec.model);
            world.assert_no_record(&spec.model);
        }
    });
}

fn spec_variants(base: &ModelSpec) -> Vec<(&'static str, ModelSpec, LifecycleConfig)> {
    let mut variants = Vec::new();
    let mut change = |what, edit: &dyn Fn(&mut ModelSpec, &mut LifecycleConfig)| {
        let mut spec = base.clone();
        let mut config = config();
        edit(&mut spec, &mut config);
        variants.push((what, spec, config));
    };
    change("image", &|spec, _| spec.image.push('2'));
    change("command", &|spec, _| spec.command.push("-v".to_string()));
    change("port", &|spec, _| spec.port = 8081);
    change("env", &|spec, _| {
        spec.env.insert("A".to_string(), "1".to_string());
    });
    change("volumes", &|spec, _| {
        spec.volumes.push(volume("weights", "/models"))
    });
    change("devices", &|spec, _| {
        spec.devices.push("/dev/null".to_string())
    });
    change("ttl", &|_, config| {
        config.heartbeat_ttl = Duration::from_secs(601)
    });
    change("grace", &|_, config| {
        config.stop_grace = Duration::from_secs(2)
    });
    variants
}

#[test]
fn c12_spec_change_with_other_holders_conflicts_and_keeps_the_container() {
    scenario(|world| {
        let base = spec("conflict");
        let holder = acquire(&world.quiet(), &base);
        for (what, spec, config) in spec_variants(&base) {
            let result = world.quiet_with(config).acquire(&spec);
            assert!(
                matches!(
                    &result,
                    Err(LifecycleError::SpecConflict { name })
                        if *name == base.model.container_name()
                ),
                "{what}: {result:?}"
            );
            assert_eq!(world.id_of(&base.model), holder.container_id(), "{what}");
            world.assert_held(&base.model);
        }
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(release(holder), Released::Stopped);
    });
}

#[test]
fn c12_stopped_container_with_another_spec_conflicts_while_held() {
    scenario(|world| {
        let base = spec("stopped-conflict");
        let holder = acquire(&world.quiet(), &base);
        let name = base.model.container_name();
        world.fs().set_state(&name, ContainerState::Stopped);
        let mut changed = base.clone();
        changed.image.push('2');
        let result = world.quiet().acquire(&changed);
        assert!(
            matches!(result, Err(LifecycleError::SpecConflict { .. })),
            "{result:?}"
        );
        assert_eq!(world.id_of(&base.model), holder.container_id());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_held(&base.model);
    });
}

#[test]
fn c12_owned_container_without_a_spec_label_is_replaced_when_unheld() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("unlabelled-spec");
        let mut labels = world.labels(&spec);
        labels.remove(SPEC_LABEL);
        let old = world.fs().insert(
            &spec.model.container_name(),
            labels,
            ContainerState::Running,
        );
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c12_spec_change_without_holders_replaces_the_container() {
    scenario(|world| {
        let base = spec("upgrade");
        let leaser = world.quiet();
        let first = acquire(&leaser, &base);
        let old = first.container_id().to_string();
        discard(first);
        let mut changed = base.clone();
        changed.image.push('2');
        let second = acquire(&leaser, &changed);
        assert_ne!(second.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        let labels = world.container(&base.model).expect("container").labels;
        assert_eq!(
            labels.get(SPEC_LABEL),
            world.labels(&changed).get(SPEC_LABEL)
        );
    });
}

#[test]
fn c12_reordered_volumes_and_devices_share_the_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let mut forward = spec("ordering");
        forward.volumes = vec![volume("one", "/one"), volume("two", "/two")];
        forward.devices = vec!["/dev/null".to_string(), "/dev/zero".to_string()];
        let mut backward = forward.clone();
        backward.volumes.reverse();
        backward.devices.reverse();
        let a = acquire(&leaser, &forward);
        let b = acquire(&leaser, &backward);
        assert_eq!(a.container_id(), b.container_id());
    });
}

#[test]
fn c13_model_missing_fails_at_once() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("absent-weights");
        world.fs().set_readiness(Readiness::ModelMissing);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                &result,
                Err(LifecycleError::ModelMissing { model }) if model == spec.model.as_str()
            ),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Probe), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
        world.assert_no_record(&spec.model);
        assert_heartbeats_stopped(&world);
    });
}

#[test]
fn c13_not_ready_retries_until_startup_timeout_then_unhealthy() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let config = virtual_config();
        let leaser = world.leaser_with(
            config.clone(),
            world.idle_spawner(),
            world.stoppable(timer.clone()),
        );
        let spec = spec("never-ready");
        world
            .fs()
            .set_readiness(Readiness::NotReady("loading".to_string()));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                &result,
                Err(LifecycleError::Unhealthy { name, .. })
                    if *name == spec.model.container_name()
            ),
            "{result:?}"
        );
        assert!(timer.elapsed() >= config.startup_timeout);
        assert!(world.spy.count(FakeOp::Probe) >= 2);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
        assert_heartbeats_stopped(&world);
    });
}

#[test]
fn c13_run_that_times_out_after_creating_removes_the_unheld_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("late-run");
        *locked(&world.spy.run_fault) = Some(RunFault::TimedOutAfterCreate);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                result,
                Err(LifecycleError::Runtime(RuntimeError::TimedOut(_)))
            ),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.spy.count(FakeOp::Remove), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c13_run_errors_fail_the_acquire_and_leave_no_lease() {
    scenario(|world| {
        let leaser = world.quiet();
        for (index, fault) in [Some(RunFault::ImageMissing), Some(RunFault::TimedOut), None]
            .into_iter()
            .enumerate()
        {
            let spec = spec(&format!("run-error-{index}"));
            *locked(&world.spy.run_fault) = fault;
            if fault.is_none() {
                world.fs().fail_next(FakeOp::Run, 1);
            }
            world.spy.forget();
            let result = leaser.acquire(&spec);
            let expected = matches!(
                (fault, &result),
                (
                    Some(RunFault::ImageMissing),
                    Err(LifecycleError::Runtime(RuntimeError::ImageMissing(_))),
                ) | (
                    Some(RunFault::TimedOut),
                    Err(LifecycleError::Runtime(RuntimeError::TimedOut(_))),
                ) | (
                    None,
                    Err(LifecycleError::Runtime(RuntimeError::Failed { .. })),
                )
            );
            assert!(expected, "{fault:?}: {result:?}");
            assert_eq!(world.spy.count(FakeOp::Run), 1);
            world.assert_unheld(&spec.model);
            assert!(world.container(&spec.model).is_none());
            *locked(&world.spy.run_fault) = None;
            release(acquire(&leaser, &spec));
        }
    });
}

#[test]
fn c13_persistent_runtime_failures_leave_no_lease() {
    scenario(|world| {
        for (index, op) in [FakeOp::StoreIdentity, FakeOp::Inspect, FakeOp::Remove]
            .into_iter()
            .enumerate()
        {
            let timer = Arc::new(ManualTimer::default());
            let leaser = world.leaser_with(
                virtual_config(),
                world.idle_spawner(),
                world.stoppable(timer),
            );
            let spec = spec(&format!("broken-{index}"));
            world.plant(&spec, ContainerState::Stopped);
            world.spy.forget();
            world.fs().fail_next(op, FOREVER);
            let result = leaser.acquire(&spec);
            assert!(result.is_err(), "{op:?}: {result:?}");
            world.fs().fail_next(op, 0);
            world.assert_unheld(&spec.model);
            assert_eq!(world.spy.count(FakeOp::Run), 0, "{op:?}");
            if op == FakeOp::StoreIdentity {
                assert!(world.spy.mutations().is_empty());
                assert!(world.container(&spec.model).is_some());
            }
        }
    });
}

#[test]
fn c13_failure_with_another_holder_keeps_the_container() {
    scenario(|world| {
        let spec = spec("shared-failure");
        let holder = acquire(&world.quiet(), &spec);
        let timer = Arc::new(ManualTimer::default());
        let second = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        world
            .fs()
            .set_readiness(Readiness::NotReady("busy".to_string()));
        let unhealthy = second.acquire(&spec);
        assert!(
            matches!(unhealthy, Err(LifecycleError::Unhealthy { .. })),
            "{unhealthy:?}"
        );
        world.fs().set_readiness(Readiness::ModelMissing);
        let missing = second.acquire(&spec);
        assert!(
            matches!(missing, Err(LifecycleError::ModelMissing { .. })),
            "{missing:?}"
        );
        assert_eq!(world.id_of(&spec.model), holder.container_id());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_held(&spec.model);
        assert_eq!(release(holder), Released::Stopped);
    });
}

#[test]
fn c13_failure_without_holders_removes_an_adopted_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("adopted-failure");
        let old = world.plant(&spec, ContainerState::Running);
        world.fs().set_readiness(Readiness::ModelMissing);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::ModelMissing { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c14_acquire_times_out_on_a_busy_ctl_without_mutation() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let spawner = Arc::new(NoopSpawner::default());
        let config = virtual_config();
        let leaser = world.leaser_with(
            config.clone(),
            spawner.clone(),
            world.stoppable(timer.clone()),
        );
        let spec = spec("busy-acquire");
        world.plant(&spec, ContainerState::Stopped);
        let ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(
                &result,
                Err(LifecycleError::LockTimeout { path })
                    if path.file_name() == world.path(&spec.model, "ctl").file_name()
            ),
            "{result:?}"
        );
        assert!(timer.elapsed() >= config.lock_timeout);
        assert!(world.spy.mutations().is_empty());
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 0);
        world.assert_unheld(&spec.model);
        drop(ctl);
    });
}

#[test]
fn c14_release_times_out_but_has_given_up_its_lease() {
    scenario(|world| {
        let leaser = world.quiet_with(LifecycleConfig {
            lock_timeout: Duration::from_secs(2),
            ..config()
        });
        let spec = spec("busy-release");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        let ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        let result = lease.release();
        assert!(
            matches!(result, Err(LifecycleError::LockTimeout { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_unheld(&spec.model);
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
        drop(ctl);
        assert_eq!(acquire(&leaser, &spec).container_id(), id);
    });
}

#[test]
fn c14_acquire_and_release_proceed_once_ctl_is_freed() {
    scenario(|world| {
        let leaser = Arc::new(world.quiet());
        let spec = spec("patient");
        let model = spec.model.clone();
        let ctl = Held::exclusive(&world.path(&model, "ctl"));
        let worker = Arc::clone(&leaser);
        let pending = Pending::start(move || worker.acquire(&spec));
        pending.assert_blocked("acquire under a busy ctl");
        assert!(world.spy.mutations().is_empty());
        drop(ctl);
        let lease = pending.finish("acquire").expect("acquire");
        let ctl = Held::exclusive(&world.path(&model, "ctl"));
        let pending = Pending::start(move || lease.release());
        pending.assert_blocked("release under a busy ctl");
        eventually("the lease is given up", || {
            is_free(&world.path(&model, "lease"))
        });
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        drop(ctl);
        assert_eq!(
            pending.finish("release").expect("release"),
            Released::Stopped
        );
    });
}

fn assert_mismatch<T: std::fmt::Debug>(
    result: Result<T, LifecycleError>,
    expected_recorded: &str,
    expected_found: &str,
) {
    assert!(
        matches!(
            &result,
            Err(LifecycleError::StoreMismatch { recorded, found })
                if recorded == expected_recorded && found == expected_found
        ),
        "{result:?}"
    );
}

#[test]
fn c15_first_writer_records_the_store() {
    scenario(|world| {
        let leaser = world.quiet();
        let store = world.locks.join("store");
        assert!(!store.exists());
        release(acquire(&leaser, &spec("first-writer")));
        let recorded = fs::read_to_string(&store).expect("store file");
        assert!(recorded.contains("fake-store"), "{recorded:?}");
    });
}

#[test]
fn c15_acquire_with_another_store_fails_before_mutation() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        release(acquire(&leaser, &spec("seed")));
        let recorded = fs::read(world.locks.join("store")).expect("store file");
        world.fs().set_store_identity("store-b");
        let spec = spec("other-store");
        world.plant(&spec, ContainerState::Stopped);
        world.spy.forget();
        assert_mismatch(leaser.acquire(&spec), "store-a", "store-b");
        assert!(world.spy.mutations().is_empty());
        assert!(world.container(&spec.model).is_some());
        world.assert_unheld(&spec.model);
        assert_eq!(
            fs::read(world.locks.join("store")).expect("store file"),
            recorded
        );
    });
}

#[test]
fn c15_release_with_another_store_removes_nothing() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        let spec = spec("release-store");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.fs().set_store_identity("store-b");
        assert_mismatch(lease.release(), "store-a", "store-b");
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_unheld(&spec.model);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c15_sweep_with_another_store_removes_nothing() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        let spec = spec("sweep-store");
        discard(acquire(&leaser, &spec));
        world.fs().set_store_identity("store-b");
        world.spy.forget();
        assert_mismatch(leaser.sweep(), "store-a", "store-b");
        assert!(world.spy.mutations().is_empty());
        assert!(world.container(&spec.model).is_some());
    });
}

#[test]
fn c15_pending_record_is_left_alone_under_another_store() {
    scenario(|world| {
        let leaser = world.quiet();
        world.fs().set_store_identity("store-a");
        let spec = spec("pending-store");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.fs().set_store_identity("store-b");
        world.spy.forget();
        assert_mismatch(leaser.acquire(&spec), "store-a", "store-b");
        assert_mismatch(leaser.sweep(), "store-a", "store-b");
        assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
        world.assert_record(&spec.model, &old);
        assert_eq!(world.id_of(&spec.model), old);
    });
}

#[test]
fn c15_concurrent_first_writers_agree_on_one_store() {
    scenario(|world| {
        let first = Spy::open(&world.root.join("fake-a"));
        let second = Spy::open(&world.root.join("fake-b"));
        first.fs.set_store_identity("store-a");
        second.fs.set_store_identity("store-b");
        for round in 0..6 {
            let _ = fs::remove_file(world.locks.join("store"));
            let leasers = [&first, &second].map(|spy| {
                world.leaser_over(
                    Arc::clone(spy),
                    config(),
                    world.idle_spawner(),
                    world.real_timer(),
                )
            });
            let barrier = Barrier::new(6);
            let winners: BTreeSet<usize> = thread::scope(|scope| {
                let workers: Vec<_> = (0..6)
                    .map(|worker| {
                        let (leasers, barrier) = (&leasers, &barrier);
                        scope.spawn(move || {
                            let spec = spec(&format!("race-{round}-{worker}"));
                            barrier.wait();
                            match leasers[worker % 2].acquire(&spec) {
                                Ok(lease) => {
                                    discard(lease);
                                    Some(worker % 2)
                                }
                                Err(LifecycleError::StoreMismatch { .. }) => None,
                                Err(error) => panic!("unexpected error: {error}"),
                            }
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .filter_map(|worker| worker.join().expect("worker"))
                    .collect()
            });
            assert_eq!(winners.len(), 1, "round {round}: {winners:?}");
        }
    });
}

#[test]
fn c16_ctl_is_free_after_acquire_release_and_failure() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("ctl-free");
        let ctl = world.path(&spec.model, "ctl");
        let a = acquire(&leaser, &spec);
        assert!(ctl.exists());
        assert!(is_free(&ctl));
        let b = acquire(&leaser, &spec);
        assert!(is_free(&ctl));
        release(a);
        assert!(is_free(&ctl));
        release(b);
        assert!(is_free(&ctl));
        world.fs().set_readiness(Readiness::ModelMissing);
        assert!(leaser.acquire(&spec).is_err());
        assert!(is_free(&ctl));
    });
}

#[test]
fn c16_each_lease_keeps_its_own_lock() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("independent");
        let a = acquire(&leaser, &spec);
        world.assert_held(&spec.model);
        let b = acquire(&leaser, &spec);
        let c = acquire(&leaser, &spec);
        let open = descriptors_on(&world.path(&spec.model, "lease"));
        assert!(open.len() >= 3, "leases share descriptors: {open:?}");
        release(a);
        world.assert_held(&spec.model);
        discard(c);
        world.assert_held(&spec.model);
        world.fs().set_readiness(Readiness::ModelMissing);
        assert!(leaser.acquire(&spec).is_err());
        world.assert_held(&spec.model);
        let shared = Held::shared(&world.path(&spec.model, "lease"));
        drop(shared);
        world.assert_held(&spec.model);
        discard(b);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c16_lock_files_persist_and_keep_their_inode() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("persistent");
        let paths = ["ctl", "lease", "watchdog"].map(|ext| world.path(&spec.model, ext));
        release(acquire(&leaser, &spec));
        let inodes = paths
            .clone()
            .map(|path| fs::metadata(path).expect("lock file").ino());
        eventually("the watchdog exits", || is_free(&paths[2]));
        release(acquire(&leaser, &spec));
        discard(acquire(&leaser, &spec));
        eventually("the watchdog removes the container", || {
            world.container(&spec.model).is_none() && is_free(&paths[2])
        });
        for (path, inode) in paths.iter().zip(inodes) {
            assert_eq!(fs::metadata(path).expect("lock file").ino(), inode);
        }
    });
}

#[test]
fn c16_a_lock_on_a_replaced_file_is_not_trusted() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("replaced-ctl");
        let ctl = world.path(&spec.model, "ctl");
        let old = Held::exclusive(&ctl);
        let pending = Pending::start(move || leaser.acquire(&spec));
        pending.assert_blocked("acquire under the old ctl");
        let staged = world.locks.join("staged-ctl");
        let new = Held::exclusive(&staged);
        fs::rename(&staged, &ctl).expect("replace ctl");
        drop(old);
        pending.assert_blocked("acquire under the replacement ctl");
        assert!(world.spy.mutations().is_empty());
        drop(new);
        pending.finish("acquire").expect("acquire");
    });
}

#[test]
fn c16_a_wait_for_the_lease_lock_has_a_deadline() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let spawner = Arc::new(NoopSpawner::default());
        let leaser = world.leaser_with(virtual_config(), spawner.clone(), world.stoppable(timer));
        let spec = spec("blocked-lease");
        world.plant(&spec, ContainerState::Stopped);
        let blocker = Held::exclusive(&world.path(&spec.model, "lease"));
        let result = leaser.acquire(&spec);
        assert!(result.is_err(), "{result:?}");
        assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 0);
        assert!(is_free(&world.path(&spec.model, "ctl")));
        drop(blocker);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c16_a_transaction_never_takes_another_models_ctl() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let other = key("unrelated");
        let _ctl = Held::exclusive(&world.path(&other, "ctl"));
        let spec = spec("independent-ctl");
        Pending::start(move || {
            release(acquire(&leaser, &spec));
        })
        .finish("acquire and release beside a busy model");
    });
}

#[test]
fn c17_forked_child_does_not_keep_a_released_or_dropped_lease() {
    scenario(|world| {
        let leaser = world.quiet();
        for (name, dropped) in [("forked-release", false), ("forked-drop", true)] {
            let spec = spec(name);
            let lease = acquire(&leaser, &spec);
            let pid = world.fork_holder(&world.path(&spec.model, "lease"));
            if dropped {
                discard(lease);
                world.assert_unheld(&spec.model);
            } else {
                assert_eq!(release(lease), Released::Stopped);
                world.assert_unheld(&spec.model);
            }
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "child is still alive");
            locked(&world.forks).retain(|other| *other != pid);
            reap(pid);
        }
    });
}

#[test]
fn c17_spawned_program_does_not_keep_a_released_lease() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("spawned-child");
        let lease = acquire(&leaser, &spec);
        let child = Command::new("sleep")
            .arg("120")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        locked(&world.children).push(child);
        assert_eq!(release(lease), Released::Stopped);
        world.assert_unheld(&spec.model);
        let alive = locked(&world.children)
            .iter_mut()
            .all(|child| child.try_wait().expect("child state").is_none());
        assert!(alive);
    });
}

#[test]
fn c18_release_reports_still_held_then_stopped() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("outcomes");
        let a = acquire(&leaser, &spec);
        let b = acquire(&leaser, &spec);
        let id = a.container_id().to_string();
        assert_eq!(release(a), Released::StillHeld);
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        assert_eq!(release(b), Released::Stopped);
        assert!(world.container(&spec.model).is_none());
        assert_eq!(world.spy.count_for(FakeOp::Remove, &id), 1);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c18_release_without_an_owned_container_reports_already_absent() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("vanished");
        let lease = acquire(&leaser, &spec);
        world.fs().delete(&spec.model.container_name());
        assert_eq!(release(lease), Released::AlreadyAbsent);
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
    });
}

#[test]
fn c18_release_removes_whatever_owned_container_remains() {
    scenario(|world| {
        let leaser = world.quiet();
        let replaced = spec("replaced-owned");
        let lease = acquire(&leaser, &replaced);
        world.fs().delete(&replaced.model.container_name());
        let newer = world.plant(&replaced, ContainerState::Running);
        assert_eq!(release(lease), Released::Stopped);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &newer), 1);
        assert!(world.container(&replaced.model).is_none());
        let stopped = spec("stopped-owned");
        let lease = acquire(&leaser, &stopped);
        world
            .fs()
            .set_state(&stopped.model.container_name(), ContainerState::Stopped);
        assert_eq!(release(lease), Released::Stopped);
        assert!(world.container(&stopped.model).is_none());
    });
}

fn leave_pending_record(world: &World, leaser: &ModelLeaser, spec: &ModelSpec) -> String {
    let lease = acquire(leaser, spec);
    let id = lease.container_id().to_string();
    world.fs().fail_next(FakeOp::Remove, 1);
    let result = lease.release();
    assert!(
        matches!(
            result,
            Err(LifecycleError::Runtime(RuntimeError::Failed { .. }))
        ),
        "{result:?}"
    );
    id
}

#[test]
fn c18_failed_removal_returns_the_error_and_keeps_the_record() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("stuck");
        let id = leave_pending_record(&world, &leaser, &spec);
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c19_drop_makes_no_runtime_call_and_frees_the_lock() {
    scenario(|world| {
        let leaser = world.quiet_with(silent_config());
        let spec = spec("silent-drop");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        thread::sleep(STAYS_BLOCKED);
        world.spy.forget();
        discard(lease);
        world.assert_unheld(&spec.model);
        thread::sleep(STAYS_BLOCKED);
        assert!(world.spy.calls().is_empty(), "{:?}", world.spy.calls());
        assert_eq!(world.id_of(&spec.model), id);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c19_dropped_lease_stops_heartbeating() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("quiet-after-drop");
        let lease = acquire(&leaser, &spec);
        eventually("beats flow", || world.spy.count(FakeOp::Heartbeat) >= 3);
        discard(lease);
        thread::sleep(STAYS_BLOCKED);
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED * 2);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
    });
}

#[test]
fn c19_drop_does_not_wait_for_ctl_or_the_runtime() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("unblockable-drop");
        let lease = acquire(&leaser, &spec);
        let _ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        for op in ALL_OPS {
            world.fs().pause(op);
        }
        eventually("a heartbeat is in flight", || {
            !world.fs().waiting(FakeOp::Heartbeat).is_empty()
        });
        Pending::start(move || discard(lease)).finish("drop");
        world.assert_unheld(&spec.model);
        assert_eq!(world.fs().waiting(FakeOp::Heartbeat).len(), 1);
        for op in ALL_OPS {
            world.fs().resume(op);
        }
    });
}

#[test]
fn c19_watchdog_removes_the_container_after_the_last_drop() {
    scenario(|world| {
        let (leaser, _) = world.live();
        let spec = spec("dropped");
        let a = acquire(&leaser, &spec);
        let b = acquire(&leaser, &spec);
        let id = a.container_id().to_string();
        discard(a);
        thread::sleep(STAYS_BLOCKED);
        assert_eq!(world.id_of(&spec.model), id);
        discard(b);
        eventually("the container is removed", || {
            world.container(&spec.model).is_none()
        });
        eventually("the watchdog exits", || {
            is_free(&world.path(&spec.model, "watchdog"))
        });
        world.assert_no_record(&spec.model);
        assert_events_alternate(&world.fs().events());
    });
}

#[test]
fn c20_record_exists_during_removal_and_is_deleted_after_confirmation() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("recorded");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.assert_no_record(&spec.model);
        world.spy.forget();
        world.fs().pause(FakeOp::Remove);
        let pending = Pending::start(move || lease.release());
        eventually("the removal starts", || {
            !world.fs().waiting(FakeOp::Remove).is_empty()
        });
        world.assert_record(&spec.model, &id);
        world.fs().resume(FakeOp::Remove);
        assert_eq!(
            pending.finish("release").expect("release"),
            Released::Stopped
        );
        world.assert_no_record(&spec.model);
        let calls = world.spy.calls();
        let removal = calls
            .iter()
            .position(|call| call.op == FakeOp::Remove)
            .expect("removal");
        assert_eq!(calls[removal].arg, id);
        assert!(
            calls[removal..]
                .iter()
                .any(|call| matches!(call.op, FakeOp::Inspect | FakeOp::List)),
            "removal was not confirmed"
        );
    });
}

#[test]
fn c20_unconfirmed_removal_keeps_the_record() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("unconfirmed");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.spy.blind_after_remove.store(true, Ordering::SeqCst);
        let result = lease.release();
        assert!(result.is_err(), "{result:?}");
        world.assert_record(&spec.model, &id);
        world.spy.blind_after_remove.store(false, Ordering::SeqCst);
        world.fs().fail_next(FakeOp::Inspect, 0);
        world.fs().fail_next(FakeOp::List, 0);
        let next = acquire(&leaser, &spec);
        assert_ne!(next.container_id(), id);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_removal_that_left_the_container_is_not_reported_as_stopped() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("lying-remove");
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        let result = lease.release();
        assert!(!matches!(result, Ok(Released::Stopped)), "{result:?}");
        assert!(!matches!(result, Ok(Released::AlreadyAbsent)), "{result:?}");
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

#[test]
fn c20_acquire_completes_a_pending_record_and_never_adopts_it() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("pending");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.spy.forget();
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert!(world.spy.position(FakeOp::Remove) < world.spy.position(FakeOp::Run));
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_acquire_fails_while_a_recorded_removal_cannot_complete() {
    scenario(|world| {
        let spec = spec("unremovable");
        let old = leave_pending_record(&world, &world.quiet(), &spec);
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        world.spy.forget();
        world.fs().fail_next(FakeOp::Remove, FOREVER);
        let result = leaser.acquire(&spec);
        assert!(result.is_err(), "{result:?}");
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 0);
        world.assert_record(&spec.model, &old);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c20_record_of_an_already_gone_container_is_cleared() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("already-gone");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.fs().delete(&spec.model.container_name());
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_sweep_completes_a_pending_record() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("swept-record");
        let old = leave_pending_record(&world, &leaser, &spec);
        world.spy.forget();
        leaser.sweep().expect("sweep");
        assert!(world.spy.count_for(FakeOp::Remove, &old) >= 1);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_watchdog_completes_a_pending_record_before_touching_the_container() {
    scenario(|world| {
        let spec = spec("watched-record");
        let old = leave_pending_record(&world, &world.quiet(), &spec);
        for file in locked(&world.idle).drain(..) {
            fs4::FileExt::unlock(&file).expect("release idle watchdog");
        }
        world.spy.forget();
        world
            .watch(world.request(&spec.model, config()))
            .assert_finished();
        assert!(world.spy.count_for(FakeOp::Remove, &old) >= 1);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c20_release_completes_a_pending_record_while_others_hold() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("release-record");
        let first = acquire(&leaser, &spec);
        let second = acquire(&leaser, &spec);
        let old = first.container_id().to_string();
        world.fs().expire(&spec.model.container_name());
        world.fs().fail_next(FakeOp::Remove, 1);
        let failed = leaser.acquire(&spec);
        assert!(failed.is_err(), "{failed:?}");
        world.assert_record(&spec.model, &old);
        assert_eq!(world.id_of(&spec.model), old);
        world.spy.forget();
        assert_eq!(release(first), Released::StillHeld);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
        world.assert_held(&spec.model);
        discard(second);
    });
}

#[test]
fn c20_acquire_never_runs_past_or_adopts_an_unconfirmed_removal() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        let spec = spec("lying-replace");
        let old = world.plant(&spec, ContainerState::Stopped);
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        let first = leaser.acquire(&spec);
        assert!(first.is_err(), "{first:?}");
        world.assert_record(&spec.model, &old);
        world
            .fs()
            .set_state(&spec.model.container_name(), ContainerState::Running);
        world.spy.forget();
        let second = leaser.acquire(&spec);
        assert!(second.is_err(), "{second:?}");
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &old), 0);
        assert_eq!(world.spy.count(FakeOp::Probe), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 0);
        world.assert_record(&spec.model, &old);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c20_sweep_does_not_claim_an_unconfirmed_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("lying-sweep");
        discard(acquire(&leaser, &spec));
        let id = world.id_of(&spec.model);
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        if let Ok(names) = leaser.sweep() {
            assert!(names.is_empty(), "{names:?}");
        }
        assert!(world.spy.count_for(FakeOp::Remove, &id) >= 1);
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

#[test]
fn c21_periodic_heartbeats_keep_a_short_ttl_container_alive() {
    scenario(|world| {
        let leaser = world.quiet_with(slow_beat_config());
        let spec = spec("short-ttl");
        let lease = acquire(&leaser, &spec);
        thread::sleep(slow_beat_config().heartbeat_ttl * 2);
        assert!(events_of(world.fs(), FakeEventKind::Expired).is_empty());
        assert_eq!(world.id_of(&spec.model), lease.container_id());
        assert!(!lease.is_lost());
    });
}

#[test]
fn c21_heartbeat_precedes_the_first_probe() {
    scenario(|world| {
        let leaser = world.quiet_with(silent_config());
        let created = spec("beat-created");
        let adopted = spec("beat-adopted");
        let planted = world.plant(&adopted, ContainerState::Running);
        for spec in [created, adopted] {
            world.spy.forget();
            let lease = leaser.acquire(&spec).expect("acquire");
            let beat = world.spy.position(FakeOp::Heartbeat).expect("beat");
            let probe = world.spy.position(FakeOp::Probe).expect("probe");
            assert!(beat < probe);
            assert_eq!(world.spy.calls()[beat].arg, lease.container_id());
            discard(lease);
        }
        assert!(world.container(&key("beat-adopted")).expect("kept").id == planted);
    });
}

#[test]
fn c21_heartbeats_repeat_at_the_interval() {
    scenario(|world| {
        let interval = Duration::from_millis(200);
        let leaser = world.quiet_with(LifecycleConfig {
            heartbeat_interval: interval,
            ..config()
        });
        let started = Instant::now();
        let lease = acquire(&leaser, &spec("periodic"));
        eventually("periodic beats arrive", || {
            world.spy.count_for(FakeOp::Heartbeat, lease.container_id()) >= 6
        });
        thread::sleep(Duration::from_secs(1));
        let beats = world.spy.count(FakeOp::Heartbeat);
        let intervals = started.elapsed().as_millis() / interval.as_millis();
        assert!(
            u128::try_from(beats).expect("count") <= intervals * 2 + 3,
            "{beats} beats in {intervals} intervals"
        );
    });
}

#[test]
fn c21_heartbeats_continue_during_the_health_wait() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("warming");
        world
            .fs()
            .set_readiness(Readiness::NotReady("warming".to_string()));
        world.fs().pause(FakeOp::Probe);
        let pending = Pending::start(move || leaser.acquire(&spec));
        eventually("the acquire is inside a probe", || {
            !world.fs().waiting(FakeOp::Probe).is_empty()
        });
        let before = world.spy.count(FakeOp::Heartbeat);
        eventually("beats arrive while the probe blocks", || {
            world.spy.count(FakeOp::Heartbeat) >= before + 4
        });
        pending.assert_blocked("acquire inside a probe");
        world.fs().set_readiness(Readiness::Ready);
        world.fs().resume(FakeOp::Probe);
        pending.finish("acquire").expect("acquire");
    });
}

#[test]
fn c21_heartbeats_need_no_async_runtime_progress() {
    scenario(|world| {
        let leaser = world.quiet();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let lease = acquire(&leaser, &spec("blocked-executor"));
            let before = world.spy.count(FakeOp::Heartbeat);
            eventually("beats arrive while the executor is blocked", || {
                world.spy.count(FakeOp::Heartbeat) >= before + 4
            });
            discard(lease);
        });
    });
}

#[test]
fn c21_release_joins_the_heartbeat_and_none_starts_afterwards() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("joined");
        let lease = acquire(&leaser, &spec);
        world.fs().pause(FakeOp::Heartbeat);
        eventually("a heartbeat is in flight", || {
            !world.fs().waiting(FakeOp::Heartbeat).is_empty()
        });
        let pending = Pending::start(move || lease.release());
        pending.assert_blocked("release with a heartbeat in flight");
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.fs().resume(FakeOp::Heartbeat);
        assert_eq!(
            pending.finish("release").expect("release"),
            Released::Stopped
        );
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED * 2);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
    });
}

#[test]
fn c21_no_heartbeat_after_a_still_held_release() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("one-of-two");
        let a = acquire(&leaser, &spec);
        let b = acquire(&leaser, &spec);
        assert_eq!(release(a), Released::StillHeld);
        assert_eq!(release(b), Released::Stopped);
        let beats = world.spy.count(FakeOp::Heartbeat);
        thread::sleep(STAYS_BLOCKED * 2);
        assert_eq!(world.spy.count(FakeOp::Heartbeat), beats);
    });
}

#[test]
fn c21_expired_reply_during_acquire_replaces_the_container() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("expired-adoptee");
        let old = world.plant(&spec, ContainerState::Running);
        world.fs().expire(&spec.model.container_name());
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert!(!lease.is_lost());
    });
}

#[test]
fn c21_failed_heartbeats_are_retried() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("flaky-beats");
        world.fs().fail_next(FakeOp::Heartbeat, 1);
        let lease = acquire(&leaser, &spec);
        world.fs().fail_next(FakeOp::Heartbeat, 3);
        let attempts = world.spy.count(FakeOp::Heartbeat);
        let beats = events_of(world.fs(), FakeEventKind::Beat).len();
        eventually("beats recover", || {
            world.spy.count(FakeOp::Heartbeat) >= attempts + 5
                && events_of(world.fs(), FakeEventKind::Beat).len() >= beats + 2
        });
        assert!(!lease.is_lost());
        assert_eq!(world.id_of(&spec.model), lease.container_id());
    });
}

#[test]
fn c22_healthy_lease_is_not_lost_and_failed_calls_do_not_lose_it() {
    scenario(|world| {
        let leaser = world.quiet();
        let lease = acquire(&leaser, &spec("healthy"));
        eventually("beats flow", || world.spy.count(FakeOp::Heartbeat) >= 5);
        assert!(!lease.is_lost());
        world.fs().fail_next(FakeOp::Heartbeat, FOREVER);
        let before = world.spy.count(FakeOp::Heartbeat);
        eventually("failing beats are retried", || {
            world.spy.count(FakeOp::Heartbeat) >= before + 5
        });
        assert!(!lease.is_lost());
    });
}

fn becomes_lost(world: Arc<World>, damage: impl Fn(&World, &ModelKey)) {
    let leaser = world.quiet();
    let spec = spec("doomed");
    let lease = acquire(&leaser, &spec);
    assert!(!lease.is_lost());
    damage(&world, &spec.model);
    eventually("the lease is lost", || lease.is_lost());
    thread::sleep(STAYS_BLOCKED);
    assert!(lease.is_lost());
}

#[test]
fn c22_deleted_container_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            world.fs().delete(&model.container_name());
        });
    });
}

#[test]
fn c22_stopped_container_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            world
                .fs()
                .set_state(&model.container_name(), ContainerState::Stopped);
        });
    });
}

#[test]
fn c22_expired_container_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            world.fs().expire(&model.container_name());
        });
    });
}

#[test]
fn c22_replaced_lease_file_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            let path = world.path(model, "lease");
            fs::rename(&path, world.locks.join("moved-lease")).expect("move lease");
            drop(open_lock(&path));
        });
    });
}

#[test]
fn c22_missing_lease_file_makes_the_lease_lost() {
    scenario(|world| {
        becomes_lost(world, |world, model| {
            fs::rename(world.path(model, "lease"), world.locks.join("moved-lease"))
                .expect("move lease");
        });
    });
}

#[test]
fn c22_new_acquire_repairs_the_model_and_lost_stays_true() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("repaired");
        let lost = acquire(&leaser, &spec);
        world.fs().delete(&spec.model.container_name());
        eventually("the lease is lost", || lost.is_lost());
        let fresh = acquire(&leaser, &spec);
        assert_ne!(fresh.container_id(), lost.container_id());
        assert_eq!(world.id_of(&spec.model), fresh.container_id());
        thread::sleep(STAYS_BLOCKED);
        assert!(lost.is_lost());
        assert!(!fresh.is_lost());
        discard(lost);
        world.assert_held(&spec.model);
        assert_eq!(release(fresh), Released::Stopped);
    });
}

#[test]
fn c23_sweep_of_nothing_is_empty() {
    scenario(|world| {
        let leaser = world.quiet();
        assert!(leaser.sweep().expect("sweep").is_empty());
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c23_sweep_removes_unheld_containers_in_any_state() {
    scenario(|world| {
        let leaser = world.quiet();
        let states = [
            ContainerState::Running,
            ContainerState::Stopped,
            ContainerState::Paused,
            ContainerState::Unknown("odd".to_string()),
        ];
        let mut names = Vec::new();
        for (index, state) in states.into_iter().enumerate() {
            let spec = spec(&format!("orphan-{index}"));
            discard(acquire(&leaser, &spec));
            world.fs().set_state(&spec.model.container_name(), state);
            names.push(spec.model.container_name());
        }
        let planted = spec("orphan-never-locked");
        world.plant(&planted, ContainerState::Running);
        names.push(planted.model.container_name());
        let mut swept = leaser.sweep().expect("sweep");
        swept.sort();
        names.sort();
        assert_eq!(swept, names);
        assert!(world.fs().containers().is_empty());
        for index in 0..4 {
            world.assert_no_record(&key(&format!("orphan-{index}")));
        }
        assert!(leaser.sweep().expect("second sweep").is_empty());
    });
}

#[test]
fn c23_sweep_skips_held_containers() {
    scenario(|world| {
        let leaser = world.quiet();
        let held = spec("sweep-held");
        let orphan = spec("sweep-orphan");
        let lease = acquire(&leaser, &held);
        discard(acquire(&leaser, &orphan));
        assert_eq!(
            leaser.sweep().expect("sweep"),
            vec![orphan.model.container_name()]
        );
        assert_eq!(world.id_of(&held.model), lease.container_id());
        world.assert_held(&held.model);
        assert!(world.container(&orphan.model).is_none());
    });
}

#[test]
fn c23_sweep_skips_a_busy_ctl_without_waiting() {
    scenario(|world| {
        let leaser = world.quiet();
        let busy = spec("sweep-busy");
        let idle = spec("sweep-idle");
        discard(acquire(&leaser, &busy));
        discard(acquire(&leaser, &idle));
        let _ctl = Held::exclusive(&world.path(&busy.model, "ctl"));
        let swept = Pending::start(move || leaser.sweep())
            .finish("sweep with a busy ctl")
            .expect("sweep");
        assert_eq!(swept, vec![idle.model.container_name()]);
        assert!(world.container(&busy.model).is_some());
    });
}

#[test]
fn c23_sweep_considers_only_its_own_correctly_named_containers() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("sweep-strict");
        let owned = world.labels(&spec);
        let mut other_domain = owned.clone();
        other_domain.insert(DOMAIN_LABEL.to_string(), "/elsewhere".to_string());
        let mut unmanaged = owned.clone();
        unmanaged.remove(MANAGED_LABEL);
        let mut garbage = owned.clone();
        garbage.insert(MODEL_LABEL.to_string(), "not a model!".to_string());
        let fs = world.fs();
        fs.insert("misnamed", owned.clone(), ContainerState::Running);
        fs.insert("garbage", garbage, ContainerState::Running);
        fs.insert(
            &spec.model.container_name(),
            unmanaged,
            ContainerState::Running,
        );
        fs.insert("elsewhere", other_domain, ContainerState::Running);
        let before = fs.containers();
        assert!(leaser.sweep().expect("sweep").is_empty());
        assert_eq!(fs.containers(), before);
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c23_sweep_reports_list_failures_and_never_claims_a_failed_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("sweep-failure");
        discard(acquire(&leaser, &spec));
        let id = world.id_of(&spec.model);
        world.fs().fail_next(FakeOp::List, 1);
        assert!(leaser.sweep().is_err());
        world.fs().fail_next(FakeOp::Remove, FOREVER);
        if let Ok(names) = leaser.sweep() {
            assert!(names.is_empty(), "{names:?}");
        }
        world.assert_record(&spec.model, &id);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

struct Observing {
    inner: Arc<IdleSpawner>,
    spy: Arc<Spy>,
    seen: Mutex<Vec<(WatchdogRequest, usize)>>,
}

impl WatchdogSpawner for Observing {
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
        let ctl = request
            .lock_dir
            .join(format!("{}.ctl", request.model.container_name()));
        assert!(!is_free(&ctl), "watchdog spawned outside ctl");
        locked(&self.seen).push((request.clone(), self.spy.mutations().len()));
        self.inner.spawn(request)
    }
}

#[test]
fn c24_watchdog_is_confirmed_before_any_mutation() {
    scenario(|world| {
        let spawner = Arc::new(Observing {
            inner: world.idle_spawner(),
            spy: Arc::clone(&world.spy),
            seen: Mutex::default(),
        });
        let leaser = world.leaser_with(config(), spawner.clone(), world.real_timer());
        let spec = spec("ordered");
        let old = world.plant(&spec, ContainerState::Stopped);
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        let seen = locked(&spawner.seen).clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, 0, "mutation before the watchdog");
        assert_eq!(seen[0].0, world.request(&spec.model, config()));
    });
}

#[test]
fn c24_watchdog_is_confirmed_before_a_pending_record_is_completed() {
    scenario(|world| {
        let spec = spec("ordered-record");
        let old = leave_pending_record(&world, &world.quiet(), &spec);
        for file in locked(&world.idle).drain(..) {
            fs4::FileExt::unlock(&file).expect("release idle watchdog");
        }
        let spawner = Arc::new(Observing {
            inner: world.idle_spawner(),
            spy: Arc::clone(&world.spy),
            seen: Mutex::default(),
        });
        let leaser = world.leaser_with(config(), spawner.clone(), world.real_timer());
        world.spy.forget();
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        let seen = locked(&spawner.seen).clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, 0, "mutation before the watchdog");
        assert_eq!(world.spy.count_for(FakeOp::Remove, &old), 1);
    });
}

#[test]
fn c24_held_watchdog_lock_means_no_spawn() {
    scenario(|world| {
        let spawner = Arc::new(NoopSpawner::default());
        let leaser = world.leaser_with(config(), spawner.clone(), world.real_timer());
        let spec = spec("already-watched");
        let _watchdog = Held::exclusive(&world.path(&spec.model, "watchdog"));
        let lease = acquire(&leaser, &spec);
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 0);
        release(lease);
    });
}

fn assert_unavailable(world: &World, spawner: Arc<dyn WatchdogSpawner>, name: &str) {
    let leaser = world.leaser_with(config(), spawner, world.real_timer());
    let spec = spec(name);
    world.plant(&spec, ContainerState::Stopped);
    world.spy.forget();
    let result = leaser.acquire(&spec);
    assert!(
        matches!(result, Err(LifecycleError::WatchdogUnavailable(_))),
        "{result:?}"
    );
    assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
    assert!(world.container(&spec.model).is_some());
    world.assert_unheld(&spec.model);
    assert!(is_free(&world.path(&spec.model, "ctl")));
}

#[test]
fn c24_spawn_error_fails_watchdog_unavailable_without_mutation() {
    scenario(|world| {
        assert_unavailable(
            &world,
            Arc::new(FailingSpawner(SpawnFailure::Unavailable)),
            "spawn-unavailable",
        );
        assert_unavailable(
            &world,
            Arc::new(FailingSpawner(SpawnFailure::Io)),
            "spawn-io",
        );
    });
}

#[test]
fn c24_spawn_without_a_held_lock_fails_watchdog_unavailable() {
    scenario(|world| {
        let spawner = Arc::new(NoopSpawner::default());
        assert_unavailable(&world, spawner.clone(), "spawn-noop");
        assert_eq!(spawner.calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn c24_unavailable_watchdog_leaves_other_holders_alone() {
    scenario(|world| {
        let spec = spec("survivor");
        let holder = acquire(&world.quiet(), &spec);
        for file in locked(&world.idle).drain(..) {
            fs4::FileExt::unlock(&file).expect("kill idle watchdog");
        }
        let broken = world.leaser_with(
            config(),
            Arc::new(FailingSpawner(SpawnFailure::Unavailable)),
            world.real_timer(),
        );
        let result = broken.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::WatchdogUnavailable(_))),
            "{result:?}"
        );
        assert_eq!(world.id_of(&spec.model), holder.container_id());
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        world.assert_held(&spec.model);
    });
}

#[test]
fn c24_at_most_one_watchdog_per_model_and_a_new_one_after_it_exits() {
    scenario(|world| {
        let (leaser, spawner) = world.live();
        let spec = spec("single-watchdog");
        let watchdog = world.path(&spec.model, "watchdog");
        let leases: Vec<ModelLease> = thread::scope(|scope| {
            let workers: Vec<_> = (0..5)
                .map(|_| scope.spawn(|| acquire(&leaser, &spec)))
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("worker"))
                .collect()
        });
        assert_eq!(spawner.spawned(), 1);
        assert!(!is_free(&watchdog));
        drop(leases);
        eventually("the watchdog exits", || is_free(&watchdog));
        let again = acquire(&leaser, &spec);
        assert_eq!(spawner.spawned(), 2);
        assert!(!is_free(&watchdog));
        release(again);
    });
}

#[test]
fn c25_held_lock_returns_already_running_without_ready() {
    scenario(|world| {
        let model = key("second-dog");
        let _watchdog = Held::exclusive(&world.path(&model, "watchdog"));
        let dog = world.watch(world.request(&model, config()));
        let readies = Arc::clone(&dog.readies);
        let result = dog.done.finish("second watchdog");
        assert!(
            matches!(result, Ok(WatchdogExit::AlreadyRunning)),
            "{result:?}"
        );
        assert_eq!(readies.load(Ordering::SeqCst), 0);
        assert!(world.spy.mutations().is_empty());
    });
}

#[test]
fn c25_ready_is_called_once_after_locking_and_without_ctl() {
    scenario(|world| {
        let model = key("ready-dog");
        let ctl = Held::exclusive(&world.path(&model, "ctl"));
        let _holder = Held::shared(&world.path(&model, "lease"));
        let request = world.request(&model, config());
        let spy = Arc::clone(&world.spy);
        let timer = world.real_timer();
        let path = world.path(&model, "watchdog");
        let observations = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&observations);
        let handle = thread::spawn(move || {
            let _ = run_watchdog(&request, &*spy, &*timer, &mut || {
                locked(&seen).push(!is_free(&path));
            });
        });
        eventually("ready is called while ctl is busy", || {
            assert!(
                !handle.is_finished() || !locked(&observations).is_empty(),
                "watchdog ended before ready"
            );
            !locked(&observations).is_empty()
        });
        locked(&world.threads).push(handle);
        drop(ctl);
        eventually("the watchdog works", || {
            world.spy.count(FakeOp::Inspect) >= 5
        });
        assert_eq!(*locked(&observations), vec![true]);
    });
}

#[test]
fn c25_simultaneous_watchdogs_yield_exactly_one() {
    scenario(|world| {
        let model = key("contended-dog");
        let holder = Held::shared(&world.path(&model, "lease"));
        let mut waiting: Vec<Dog> = (0..4)
            .map(|_| world.watch(world.request(&model, config())))
            .collect();
        let mut finished = 0;
        eventually("three watchdogs give way", || {
            waiting.retain(|dog| match dog.done.done.try_recv() {
                Ok(Ok(result)) => {
                    assert!(
                        matches!(result, Ok(WatchdogExit::AlreadyRunning)),
                        "{result:?}"
                    );
                    assert_eq!(dog.readies.load(Ordering::SeqCst), 0);
                    finished += 1;
                    false
                }
                Ok(Err(payload)) => panic::resume_unwind(payload),
                Err(_) => true,
            });
            finished == 3
        });
        let survivor = waiting.pop().expect("one survivor");
        eventually("the survivor is ready", || {
            survivor.readies.load(Ordering::SeqCst) == 1
        });
        drop(holder);
        survivor.assert_finished();
    });
}

#[test]
fn c26_heartbeats_while_held_then_removes_and_finishes() {
    scenario(|world| {
        let spec = spec("guarded");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let interval = Duration::from_millis(200);
        let started = Instant::now();
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                heartbeat_interval: interval,
                ..config()
            },
        ));
        dog.running_until("the watchdog beats repeatedly", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 5
        });
        let beats = world.spy.count(FakeOp::Heartbeat);
        let intervals = started.elapsed().as_millis() / interval.as_millis();
        assert!(
            u128::try_from(beats).expect("count") <= intervals * 2 + 3,
            "{beats} beats in {intervals} intervals"
        );
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
        assert_eq!(world.id_of(&spec.model), id);
        drop(holder);
        dog.assert_finished();
        assert!(world.container(&spec.model).is_none());
        assert!(is_free(&world.path(&spec.model, "watchdog")));
        assert!(is_free(&world.path(&spec.model, "ctl")));
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c26_never_waits_on_the_lease_lock() {
    scenario(|world| {
        let spec = spec("frozen-holder");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::exclusive(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, config()));
        dog.running_until("the watchdog beats", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 3
        });
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_held_container_that_is_not_running_is_neither_beaten_nor_removed() {
    scenario(|world| {
        for (index, state) in [
            ContainerState::Stopped,
            ContainerState::Paused,
            ContainerState::Unknown("odd".to_string()),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = spec(&format!("held-idle-{index}"));
            world.plant(&spec, state);
            world.spy.forget();
            let holder = Held::shared(&world.path(&spec.model, "lease"));
            let dog = world.watch(world.request(&spec.model, config()));
            dog.running_until("the watchdog inspects", || {
                world.spy.count(FakeOp::Inspect) >= 10
            });
            assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
            drop(holder);
            dog.assert_finished();
            assert!(world.container(&spec.model).is_none());
        }
    });
}

#[test]
fn c26_periodic_heartbeats_keep_a_held_short_ttl_container_alive() {
    scenario(|world| {
        let spec = spec("watched-ttl");
        let config = slow_beat_config();
        let launch = Launch::plan(&world.domain(), &spec, &config).expect("plan launch");
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        world.fs().run(&launch).expect("run");
        let id = world.id_of(&spec.model);
        let dog = world.watch(world.request(&spec.model, config.clone()));
        thread::sleep(config.heartbeat_ttl * 2);
        dog.assert_running();
        assert!(events_of(world.fs(), FakeEventKind::Expired).is_empty());
        assert_eq!(world.id_of(&spec.model), id);
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_failed_calls_while_held_are_retried() {
    scenario(|world| {
        for (index, op) in [FakeOp::Inspect, FakeOp::Heartbeat].into_iter().enumerate() {
            let spec = spec(&format!("held-retry-{index}"));
            let id = world.plant(&spec, ContainerState::Running);
            let holder = Held::shared(&world.path(&spec.model, "lease"));
            world.spy.forget();
            world.fs().fail_next(op, FOREVER);
            let dog = world.watch(world.request(&spec.model, config()));
            dog.running_until("the watchdog retries", || world.spy.count(op) >= 5);
            assert_eq!(world.spy.count(FakeOp::Remove), 0);
            world.fs().fail_next(op, 0);
            let beats = events_of(world.fs(), FakeEventKind::Beat).len();
            dog.running_until("beats recover", || {
                events_of(world.fs(), FakeEventKind::Beat).len() >= beats + 2
            });
            assert_eq!(world.id_of(&spec.model), id);
            drop(holder);
            dog.assert_finished();
        }
    });
}

#[test]
fn c26_unheld_containers_in_any_state_are_removed_without_heartbeat() {
    scenario(|world| {
        for (index, state) in [
            None,
            Some(ContainerState::Running),
            Some(ContainerState::Stopped),
            Some(ContainerState::Paused),
            Some(ContainerState::Unknown("odd".to_string())),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = spec(&format!("unheld-{index}"));
            if let Some(state) = state {
                world.plant(&spec, state);
            }
            world
                .watch(world.request(&spec.model, config()))
                .assert_finished();
            assert!(world.container(&spec.model).is_none(), "{index}");
            assert!(is_free(&world.path(&spec.model, "watchdog")));
            world.assert_no_record(&spec.model);
        }
        assert_eq!(world.spy.count(FakeOp::Heartbeat), 0);
        assert_eq!(world.spy.count(FakeOp::Run), 0);
    });
}

#[test]
fn c26_retries_failed_removals_and_inspections() {
    scenario(|world| {
        for (index, op) in [FakeOp::Remove, FakeOp::Inspect].into_iter().enumerate() {
            let spec = spec(&format!("retry-{index}"));
            world.plant(&spec, ContainerState::Running);
            world.spy.forget();
            world.fs().fail_next(op, 4);
            world
                .watch(world.request(&spec.model, config()))
                .assert_finished();
            assert!(world.spy.count(op) >= 5, "{op:?}");
            assert!(world.container(&spec.model).is_none());
            world.assert_no_record(&spec.model);
        }
    });
}

#[test]
fn c26_never_returns_while_the_container_may_remain() {
    scenario(|world| {
        for (index, op) in [FakeOp::Remove, FakeOp::Inspect].into_iter().enumerate() {
            let spec = spec(&format!("persist-{index}"));
            let id = world.plant(&spec, ContainerState::Running);
            world.spy.forget();
            world.fs().fail_next(op, FOREVER);
            let dog = world.watch(world.request(&spec.model, config()));
            dog.running_until("the watchdog keeps retrying", || world.spy.count(op) >= 8);
            assert!(!is_free(&world.path(&spec.model, "watchdog")));
            assert_eq!(world.id_of(&spec.model), id);
            world.fs().fail_next(op, 0);
            dog.assert_finished();
            assert!(world.container(&spec.model).is_none());
        }
    });
}

#[test]
fn c26_never_returns_while_a_removal_record_may_remain() {
    scenario(|world| {
        let spec = spec("lying-watchdog");
        let id = world.plant(&spec, ContainerState::Running);
        world.spy.remove_lies.store(true, Ordering::SeqCst);
        let dog = world.watch(world.request(&spec.model, config()));
        dog.running_until("the watchdog keeps retrying", || {
            world.spy.count_for(FakeOp::Remove, &id) >= 5
        });
        world.assert_record(&spec.model, &id);
        world.spy.remove_lies.store(false, Ordering::SeqCst);
        dog.assert_finished();
        assert!(world.container(&spec.model).is_none());
        world.assert_no_record(&spec.model);
    });
}

#[test]
fn c26_releases_its_lock_only_under_ctl_and_retries_lock_timeouts() {
    scenario(|world| {
        let spec = spec("ctl-bound");
        let ctl = Held::exclusive(&world.path(&spec.model, "ctl"));
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                lock_timeout: Duration::from_millis(100),
                ..config()
            },
        ));
        dog.running_until("the watchdog is ready", || {
            dog.readies.load(Ordering::SeqCst) == 1
        });
        thread::sleep(STAYS_BLOCKED * 2);
        dog.assert_running();
        assert!(!is_free(&world.path(&spec.model, "watchdog")));
        assert!(world.spy.mutations().is_empty());
        drop(ctl);
        dog.assert_finished();
        assert!(is_free(&world.path(&spec.model, "watchdog")));
    });
}

#[test]
fn c26_concurrent_acquire_and_release_never_deadlock_the_watchdog() {
    scenario(|world| {
        let spawner = world.thread_spawner();
        let eager = LifecycleConfig {
            poll_interval: Duration::from_millis(1),
            ..config()
        };
        let leaser = world.leaser_with(eager, spawner.clone(), world.real_timer());
        let spec = spec("churn");
        let watchdog = world.path(&spec.model, "watchdog");
        thread::scope(|scope| {
            for worker in 0..4 {
                let (leaser, spec, watchdog, world) = (&leaser, &spec, &watchdog, &world);
                scope.spawn(move || {
                    for round in 0..10 {
                        let lease = acquire(leaser, spec);
                        assert!(!is_free(watchdog), "held lease without watchdog");
                        assert_eq!(world.id_of(&spec.model), lease.container_id());
                        if (worker + round) % 2 == 0 {
                            discard(lease);
                        } else {
                            release(lease);
                        }
                    }
                });
            }
        });
        eventually("everything is cleaned up", || {
            world.container(&spec.model).is_none() && is_free(&watchdog)
        });
        assert!(spawner.spawned() >= 1);
        assert_events_alternate(&world.fs().events());
    });
}

#[derive(Debug, Clone)]
enum Op {
    Acquire { model: usize, leaser: usize },
    Release { pick: usize },
    Drop { pick: usize },
    Sweep,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..3_usize, 0..2_usize)
            .prop_map(|(model, leaser)| Op::Acquire { model, leaser }),
        3 => any::<usize>().prop_map(|pick| Op::Release { pick }),
        2 => any::<usize>().prop_map(|pick| Op::Drop { pick }),
        1 => Just(Op::Sweep),
    ]
}

fn follow_reference_model(world: &World, ops: &[Op]) {
    let leasers = [world.quiet(), world.quiet()];
    let specs = [spec("prop-a"), spec("prop-b"), spec("prop-c")];
    let mut containers: [Option<String>; 3] = [None, None, None];
    let mut retired: BTreeSet<String> = BTreeSet::new();
    let mut leases: Vec<(usize, ModelLease)> = Vec::new();
    for op in ops {
        match *op {
            Op::Acquire { model, leaser } => {
                let lease = acquire(&leasers[leaser], &specs[model]);
                let id = lease.container_id().to_string();
                match &containers[model] {
                    Some(existing) => assert_eq!(&id, existing),
                    None => assert!(!retired.contains(&id), "removed ID returned"),
                }
                containers[model] = Some(id);
                leases.push((model, lease));
            }
            Op::Release { pick } if !leases.is_empty() => {
                let (model, lease) = leases.swap_remove(pick % leases.len());
                let others = leases.iter().any(|(other, _)| *other == model);
                if others {
                    assert_eq!(release(lease), Released::StillHeld);
                } else {
                    assert_eq!(release(lease), Released::Stopped);
                    retired.extend(containers[model].take());
                }
            }
            Op::Drop { pick } if !leases.is_empty() => {
                discard(leases.swap_remove(pick % leases.len()));
            }
            Op::Release { .. } | Op::Drop { .. } => {}
            Op::Sweep => {
                let mut expected = Vec::new();
                for model in 0..3 {
                    let held = leases.iter().any(|(other, _)| *other == model);
                    if !held && containers[model].is_some() {
                        retired.extend(containers[model].take());
                        expected.push(specs[model].model.container_name());
                    }
                }
                expected.sort();
                let mut swept = leasers[0].sweep().expect("sweep");
                swept.sort();
                assert_eq!(swept, expected);
            }
        }
        for model in 0..3 {
            let key = &specs[model].model;
            let record = world.container(key);
            assert_eq!(
                record.as_ref().map(|record| record.id.clone()),
                containers[model],
                "model {model} after {op:?}"
            );
            let held = leases.iter().any(|(other, _)| *other == model);
            assert_eq!(!is_free(&world.path(key, "lease")), held);
            assert!(is_free(&world.path(key, "ctl")));
            world.assert_no_record(key);
        }
    }
    drop(leases);
    leasers[1].sweep().expect("final sweep");
    assert!(world.fs().containers().is_empty());
    assert_events_alternate(&world.fs().events());
}

fn interleave_with_watchdogs(world: &World, scripts: &[Vec<Op>]) {
    let (leaser, _) = world.live();
    let specs = [spec("race-a"), spec("race-b"), spec("race-c")];
    thread::scope(|scope| {
        for script in scripts {
            let (leaser, specs) = (&leaser, &specs);
            scope.spawn(move || {
                let mut leases: Vec<(usize, ModelLease)> = Vec::new();
                for op in script {
                    match *op {
                        Op::Acquire { model, .. } => {
                            leases.push((model, acquire(leaser, &specs[model])));
                        }
                        Op::Release { pick } if !leases.is_empty() => {
                            release(leases.swap_remove(pick % leases.len()).1);
                        }
                        Op::Drop { pick } if !leases.is_empty() => {
                            discard(leases.swap_remove(pick % leases.len()));
                        }
                        Op::Release { .. } | Op::Drop { .. } => {}
                        Op::Sweep => {
                            leaser.sweep().expect("sweep");
                        }
                    }
                    for (model, lease) in &leases {
                        assert_eq!(world.id_of(&specs[*model].model), lease.container_id());
                    }
                }
            });
        }
    });
    eventually("all containers and watchdogs are gone", || {
        world.fs().containers().is_empty()
            && specs
                .iter()
                .all(|spec| is_free(&world.path(&spec.model, "watchdog")))
    });
    assert_events_alternate(&world.fs().events());
}

fn check_property<S>(parent: &Path, cases: u32, strategy: S, property: impl Fn(&World, S::Value))
where
    S: Strategy,
{
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let case = AtomicUsize::new(0);
    let outcome = runner.run(&strategy, |value| {
        let root = parent.join(format!("case-{}", case.fetch_add(1, Ordering::SeqCst)));
        let world = World::new(&root);
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            property(&world, value);
            world.spy.assert_no_violations();
        }));
        world.teardown();
        match result {
            Ok(()) => Ok(()),
            Err(payload) => {
                let reason = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("property panicked");
                Err(TestCaseError::fail(reason.to_string()))
            }
        }
    });
    if let Err(error) = outcome {
        panic!("{error}");
    }
}

#[test]
fn c8_c18_c19_c23_random_interleavings_match_the_reference_model() {
    scenario_within(PROPERTY_LIMIT, |world| {
        check_property(
            &world.root,
            24,
            prop::collection::vec(op(), 1..20),
            |world, ops| follow_reference_model(world, &ops),
        );
    });
}

#[test]
fn c8_c26_random_concurrent_interleavings_with_watchdogs_keep_invariants() {
    scenario_within(PROPERTY_LIMIT, |world| {
        check_property(
            &world.root,
            12,
            prop::collection::vec(prop::collection::vec(op(), 1..8), 2..4),
            |world, scripts| interleave_with_watchdogs(world, &scripts),
        );
    });
}

#[test]
fn fake_runtime_inspects_by_name_or_id() {
    scenario(|world| {
        let fs = world.fs();
        let id = fs.insert("one", BTreeMap::new(), ContainerState::Running);
        let by_name = fs.inspect("one").expect("inspect").expect("by name");
        let by_id = fs.inspect(&id).expect("inspect").expect("by id");
        assert_eq!(by_id, by_name);
        assert_eq!(by_id.name, "one");
        fs.delete("one");
        assert_eq!(fs.inspect(&id).expect("inspect"), None);
    });
}

struct HeldThenErrs {
    inner: Arc<IdleSpawner>,
}

impl WatchdogSpawner for HeldThenErrs {
    fn spawn(&self, request: &WatchdogRequest) -> Result<(), LifecycleError> {
        self.inner.spawn(request)?;
        Err(LifecycleError::WatchdogUnavailable(
            "the watchdog exited before it was ready".to_string(),
        ))
    }
}

#[test]
fn c24_spawn_error_is_forgiven_when_another_watchdog_holds_the_lock() {
    scenario(|world| {
        let spawner = Arc::new(HeldThenErrs {
            inner: world.idle_spawner(),
        });
        let leaser = world.leaser_with(config(), spawner, world.real_timer());
        let spec = spec("orphan-watchdog");
        let lease = acquire(&leaser, &spec);
        assert!(!is_free(&world.path(&spec.model, "watchdog")));
        assert_eq!(release(lease), Released::Stopped);
    });
}

#[test]
fn c20_a_failed_remove_of_a_container_that_is_gone_completes_the_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        for (name, expired) in [("raced-stopped", false), ("raced-expired", true)] {
            let spec = spec(name);
            let state = if expired {
                ContainerState::Running
            } else {
                ContainerState::Stopped
            };
            let old = world.plant(&spec, state);
            if expired {
                world.fs().expire(&spec.model.container_name());
            }
            world.spy.fail_after_removing.store(true, Ordering::SeqCst);
            let lease = acquire(&leaser, &spec);
            assert_ne!(lease.container_id(), old);
            world.assert_no_record(&spec.model);
            assert_eq!(release(lease), Released::Stopped);
            world.assert_no_record(&spec.model);
            assert!(world.container(&spec.model).is_none());
        }
    });
}

#[test]
fn c13_one_failed_inspection_is_retried() {
    scenario(|world| {
        let leaser = world.quiet();
        let adopted = spec("flaky-adoption");
        let old = world.plant(&adopted, ContainerState::Running);
        world.fs().fail_next(FakeOp::Inspect, 1);
        let lease = acquire(&leaser, &adopted);
        assert_eq!(lease.container_id(), old);
        release(lease);

        let confirmed = spec("flaky-confirmation");
        *locked(&world.spy.probe_hook) = Some(Box::new(|fs: &FsRuntime| {
            fs.fail_next(FakeOp::Inspect, 1);
        }));
        release(acquire(&leaser, &confirmed));
    });
}

#[test]
fn c13_inspection_failures_end_at_the_startup_timeout() {
    scenario(|world| {
        let timer = Arc::new(ManualTimer::default());
        let leaser = world.leaser_with(
            virtual_config(),
            world.idle_spawner(),
            world.stoppable(timer),
        );
        let spec = spec("blind-adoption");
        world.plant(&spec, ContainerState::Running);
        world.spy.forget();
        world.fs().fail_next(FakeOp::Inspect, FOREVER);
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Unhealthy { .. })),
            "{result:?}"
        );
        assert!(world.spy.count(FakeOp::Inspect) > 3);
        assert!(world.spy.mutations().is_empty(), "{:?}", world.spy.calls());
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c20_a_failed_inspection_never_hides_a_pending_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("blind-record");
        let first = acquire(&leaser, &spec);
        let old = first.container_id().to_string();
        world.fs().expire(&spec.model.container_name());
        world.fs().fail_next(FakeOp::Remove, 1);
        let failed = leaser.acquire(&spec);
        assert!(failed.is_err(), "{failed:?}");
        world.assert_record(&spec.model, &old);
        world.fs().fail_next(FakeOp::Inspect, 1);
        let result = first.release();
        assert!(
            matches!(result, Err(LifecycleError::Runtime(_))),
            "{result:?}"
        );
        world.assert_record(&spec.model, &old);
        assert_eq!(world.id_of(&spec.model), old);
    });
}

#[test]
fn c26_beats_at_the_interval_even_when_the_poll_interval_is_longer() {
    scenario(|world| {
        let spec = spec("slow-poll");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                poll_interval: Duration::from_secs(3600),
                ..config()
            },
        ));
        dog.running_until("the watchdog beats repeatedly", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 4
        });
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_a_tiny_heartbeat_interval_does_not_spin_the_watchdog() {
    scenario(|world| {
        let spec = spec("tiny-interval");
        world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let started = Instant::now();
        let dog = world.watch(world.request(
            &spec.model,
            LifecycleConfig {
                heartbeat_interval: Duration::from_nanos(1),
                poll_interval: Duration::from_secs(3600),
                ..config()
            },
        ));
        dog.running_until("the watchdog beats repeatedly", || {
            world.spy.count(FakeOp::Heartbeat) >= 3
        });
        thread::sleep(STAYS_BLOCKED);
        let rounds = u128::try_from(world.spy.count(FakeOp::Inspect)).expect("count");
        let limit = started.elapsed().as_millis() / 10 + 3;
        assert!(rounds <= limit, "{rounds} rounds, limit {limit}");
        drop(holder);
        dog.assert_finished();
    });
}

fn slow_dog_config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_interval: Duration::from_secs(150),
        ..config()
    }
}

#[test]
fn c26_the_watchdog_follows_the_configuration_of_a_later_acquire() {
    scenario(|world| {
        let spec = spec("reconfigured");
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, slow_dog_config()));
        dog.running_until("the watchdog is ready", || {
            dog.readies.load(Ordering::SeqCst) == 1
        });
        let leaser = world.quiet_with(LifecycleConfig {
            heartbeat_interval: Duration::from_millis(50),
            ..config()
        });
        let lease = acquire(&leaser, &spec);
        let id = lease.container_id().to_string();
        discard(lease);
        let before = world.spy.count_for(FakeOp::Heartbeat, &id);
        dog.running_until("the watchdog adopts the shorter interval", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= before + 6
        });
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_a_refused_acquire_does_not_reconfigure_the_watchdog() {
    scenario(|world| {
        let spec = spec("refused");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let dog = world.watch(world.request(&spec.model, slow_dog_config()));
        dog.running_until("the first beat", || {
            world.spy.count_for(FakeOp::Heartbeat, &id) >= 1
        });
        let leaser = world.quiet_with(LifecycleConfig {
            heartbeat_interval: Duration::from_millis(50),
            stop_grace: Duration::from_secs(2),
            ..config()
        });
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::SpecConflict { .. })),
            "{result:?}"
        );
        thread::sleep(STAYS_BLOCKED);
        assert_eq!(world.spy.count_for(FakeOp::Heartbeat, &id), 1);
        drop(holder);
        dog.assert_finished();
    });
}

#[test]
fn c26_an_unreadable_published_configuration_is_ignored() {
    scenario(|world| {
        let spec = spec("garbled");
        let id = world.plant(&spec, ContainerState::Running);
        let holder = Held::shared(&world.path(&spec.model, "lease"));
        let foreign = world
            .request(&key("another-model"), slow_dog_config())
            .to_args()
            .join("\0");
        let published = world.path(&spec.model, "config");
        fs::write(&published, "garbage").expect("write");
        let dog = world.watch(world.request(&spec.model, config()));
        for contents in ["garbage".to_string(), foreign] {
            fs::write(&published, contents).expect("write");
            let before = world.spy.count_for(FakeOp::Heartbeat, &id);
            dog.running_until("the watchdog keeps its own interval", || {
                world.spy.count_for(FakeOp::Heartbeat, &id) >= before + 4
            });
        }
        drop(holder);
        dog.assert_finished();
    });
}

fn during_the_first_heartbeat(
    world: &World,
    damage: impl FnOnce(&FsRuntime, &str),
) -> Result<ModelLease, LifecycleError> {
    let leaser = world.quiet();
    let spec = spec("raced");
    let name = spec.model.container_name();
    world.fs().pause(FakeOp::Heartbeat);
    let pending = Pending::start(move || leaser.acquire(&spec));
    eventually("the first heartbeat is in flight", || {
        !world.fs().waiting(FakeOp::Heartbeat).is_empty()
    });
    damage(world.fs(), &name);
    world.fs().resume(FakeOp::Heartbeat);
    pending.finish("acquire")
}

#[test]
fn c11_created_container_stopped_before_its_first_heartbeat_fails_exited() {
    scenario(|world| {
        let result = during_the_first_heartbeat(&world, |fs, name| {
            fs.set_state(name, ContainerState::Stopped);
        });
        assert!(
            matches!(result, Err(LifecycleError::Exited { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.container(&key("raced")), None);
        world.assert_unheld(&key("raced"));
    });
}

#[test]
fn c11_created_container_that_answers_expired_is_removed_without_a_second_run() {
    scenario(|world| {
        let result = during_the_first_heartbeat(&world, |fs, name| fs.expire(name));
        assert!(
            matches!(result, Err(LifecycleError::Exited { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Run), 1);
        assert_eq!(world.container(&key("raced")), None);
        world.assert_no_record(&key("raced"));
    });
}

#[test]
fn c22_acquire_fails_when_the_lease_file_is_replaced_during_the_probe() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("swapped");
        let lease_file = world.path(&spec.model, "lease");
        let moved = world.locks.join("moved-lease");
        *locked(&world.spy.probe_hook) = Some(Box::new(move |_: &FsRuntime| {
            fs::rename(&lease_file, &moved).expect("move lease");
        }));
        let result = leaser.acquire(&spec);
        assert!(matches!(result, Err(LifecycleError::Io(_))), "{result:?}");
        assert_eq!(world.container(&spec.model), None);
    });
}

#[test]
fn c9_a_lease_whose_heartbeat_is_lost_during_the_probe_is_never_returned() {
    scenario(|world| {
        let leaser = world.quiet_with(LifecycleConfig {
            startup_timeout: Duration::from_secs(2),
            ..config()
        });
        let spec = spec("lost-in-probe");
        let spy = Arc::clone(&world.spy);
        *locked(&world.spy.probe_hook) = Some(Box::new(move |_: &FsRuntime| {
            spy.beats_gone.store(true, Ordering::SeqCst);
            eventually("a periodic heartbeat is refused", || {
                spy.sabotaged.load(Ordering::SeqCst) > 0
            });
            thread::sleep(Duration::from_secs(2));
        }));
        let result = leaser.acquire(&spec);
        assert!(
            matches!(result, Err(LifecycleError::Unhealthy { .. })),
            "{result:?}"
        );
        assert_eq!(world.spy.count(FakeOp::Probe), 1);
        world.assert_unheld(&spec.model);
    });
}

#[test]
fn c18_release_still_stops_the_container_after_the_heartbeat_thread_panicked() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("panicking-beat");
        let lease = acquire(&leaser, &spec);
        world.spy.beats_panic.store(true, Ordering::SeqCst);
        eventually("a heartbeat panics", || {
            world.spy.sabotaged.load(Ordering::SeqCst) > 0
        });
        assert_eq!(release(lease), Released::Stopped);
        assert_eq!(world.container(&spec.model), None);
    });
}

#[test]
fn c23_sweep_ignores_a_listed_container_that_vanishes_before_inspection() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("vanishing");
        world.plant(&spec, ContainerState::Running);
        world.fs().pause(FakeOp::Inspect);
        let pending = Pending::start(move || leaser.sweep());
        eventually("the sweep inspects the candidate", || {
            !world.fs().waiting(FakeOp::Inspect).is_empty()
        });
        world.fs().delete(&spec.model.container_name());
        world.fs().resume(FakeOp::Inspect);
        let swept = pending.finish("sweep").expect("sweep");
        assert!(swept.is_empty(), "{swept:?}");
        assert_eq!(world.spy.count(FakeOp::Remove), 0);
    });
}

fn refuses_to_acquire(world: &World, spec: &ModelSpec) {
    let result = world.quiet().acquire(spec);
    assert!(matches!(result, Err(LifecycleError::Io(_))), "{result:?}");
    assert_eq!(world.spy.count(FakeOp::Run), 0);
    assert_eq!(world.spy.count(FakeOp::Remove), 0);
    world.assert_unheld(&spec.model);
}

#[test]
fn c20_an_empty_removal_record_fails_closed() {
    scenario(|world| {
        let spec = spec("empty-record");
        world.domain();
        fs::write(world.path(&spec.model, "removing"), " \n").expect("empty record");
        refuses_to_acquire(&world, &spec);
    });
}

#[test]
fn c20_an_unreadable_removal_record_fails_closed() {
    scenario(|world| {
        let spec = spec("directory-record");
        world.domain();
        fs::create_dir(world.path(&spec.model, "removing")).expect("record directory");
        refuses_to_acquire(&world, &spec);
    });
}

#[test]
fn c20_a_removal_that_cannot_be_recorded_is_not_started() {
    scenario(|world| {
        let spec = spec("unrecordable");
        let id = world.plant(&spec, ContainerState::Stopped);
        fs::create_dir(world.path(&spec.model, "removing.tmp")).expect("staging directory");
        refuses_to_acquire(&world, &spec);
        assert_eq!(world.id_of(&spec.model), id);
    });
}

#[test]
fn c15_an_unreadable_store_record_fails_before_any_mutation() {
    scenario(|world| {
        let spec = spec("directory-store");
        world.domain();
        fs::create_dir(world.locks.join("store")).expect("store directory");
        refuses_to_acquire(&world, &spec);
    });
}

#[test]
fn c15_a_dangling_store_link_is_never_treated_as_a_first_write() {
    scenario(|world| {
        let spec = spec("dangling-store");
        world.domain();
        let target = world.locks.join("absent-store");
        std::os::unix::fs::symlink(&target, world.locks.join("store")).expect("dangling link");
        refuses_to_acquire(&world, &spec);
        assert!(!target.exists());
    });
}

#[test]
fn fake_runtime_reports_an_unreadable_state_file() {
    scenario(|world| {
        let state = world.root.join("fake").join("state.json");
        fs::create_dir(&state).expect("state directory");
        let result = world.fs().inspect("nanna-model-any");
        fs::remove_dir(&state).expect("restore the state path");
        assert!(result.is_err(), "{result:?}");
    });
}

#[test]
fn leaser_and_lease_debug_output_names_what_they_hold() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("debugged");
        let lease = acquire(&leaser, &spec);
        let described = format!("{leaser:?}");
        assert!(described.starts_with("ModelLeaser {"), "{described}");
        assert!(
            described.contains(&world.locks.display().to_string()),
            "{described}"
        );
        let held = format!("{lease:?}");
        assert!(held.starts_with("ModelLease {"), "{held}");
        assert!(held.contains(lease.container_id()), "{held}");
        assert!(held.contains("lost: false"), "{held}");
        assert_eq!(release(lease), Released::Stopped);
    });
}

#[test]
fn default_monotonic_timer_advances_across_a_pause() {
    let timer = MonotonicTimer::default();
    let before = timer.elapsed();
    timer.pause(Duration::from_millis(5));
    assert!(timer.elapsed() >= before + Duration::from_millis(5));
}

#[test]
fn c20_a_staging_file_left_by_a_crash_does_not_block_a_removal() {
    scenario(|world| {
        let leaser = world.quiet();
        let spec = spec("leftover-staging");
        let old = world.plant(&spec, ContainerState::Stopped);
        let staged = world.path(&spec.model, "removing.tmp");
        fs::write(&staged, "half-written").expect("leftover staging file");
        let lease = acquire(&leaser, &spec);
        assert_ne!(lease.container_id(), old);
        assert!(!staged.exists());
        world.assert_no_record(&spec.model);
        assert_eq!(release(lease), Released::Stopped);
    });
}
