#![cfg(target_os = "linux")]

use harness::model_lifecycle::fake::{FakeEvent, FakeEventKind, FakeOp, FsRuntime};
use harness::model_lifecycle::{
    run_watchdog, watchdog_main, ContainerState, Launch, LifecycleConfig, LifecycleError,
    LockDomain, ModelKey, ModelLease, ModelLeaser, ModelRuntime, ModelSpec, ProcessSpawner, Timer,
    WatchdogRequest, WatchdogSpawner, MODEL_LABEL, WATCHDOG_READY, WATCHDOG_SUBCOMMAND,
};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const ROOT_ENV: &str = "NANNA_ML_CRASH_ROOT";
const HOLDER_ENV: &str = "NANNA_ML_CRASH_HOLDER";
const TTL_ENV: &str = "NANNA_ML_CRASH_TTL_SECS";
const SPAWN_ENV: &str = "NANNA_ML_CRASH_SPAWN_DIR";
const SELF_EXE_ENV: &str = "NANNA_ML_CRASH_SELF_EXE_RECORD";
const TAG: &str = "@@nanna-holder ";
const MODEL_A: &str = "crash-alpha:test";
const MODEL_B: &str = "crash-beta:test";
const PATIENCE: Duration = Duration::from_secs(45);
const REPLY_PATIENCE: Duration = Duration::from_secs(90);
const CHILD_LIFETIME: Duration = Duration::from_secs(240);
const POLL: Duration = Duration::from_millis(10);
const LONG_TTL: u64 = 600;
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

#[used]
#[link_section = ".init_array"]
static INTERCEPT_SUBCOMMAND: extern "C" fn() = intercept_subcommand;

extern "C" fn intercept_subcommand() {
    let Ok(raw) = fs::read("/proc/self/cmdline") else {
        return;
    };
    if raw.split(|byte| *byte == 0).nth(1) != Some(WATCHDOG_SUBCOMMAND.as_bytes()) {
        return;
    }
    let mut code = 1;
    if let Some(record) = std::env::var_os(SELF_EXE_ENV) {
        if fs::write(record, &raw).is_ok() {
            let line = format!("{WATCHDOG_READY}\n");
            unsafe {
                libc::write(1, line.as_ptr().cast(), line.len());
            }
            code = 0;
        }
    }
    unsafe {
        libc::_exit(code);
    }
}

struct Clock(Instant);

impl Clock {
    fn new() -> Self {
        Self(Instant::now())
    }
}

impl Timer for Clock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }

    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

fn config(ttl_secs: u64) -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_ttl: Duration::from_secs(ttl_secs),
        heartbeat_interval: HEARTBEAT_INTERVAL,
        stop_grace: Duration::from_secs(1),
        startup_timeout: Duration::from_secs(60),
        lock_timeout: Duration::from_secs(60),
        poll_interval: Duration::from_millis(50),
        watchdog_start_timeout: Duration::from_secs(30),
    }
}

fn key(model: &str) -> ModelKey {
    ModelKey::parse(model).expect("test model name is valid")
}

fn name_of(model: &str) -> String {
    key(model).container_name()
}

fn spec(model: &str) -> ModelSpec {
    ModelSpec {
        model: key(model),
        image: "localhost/nanna-crash-test:absent".to_string(),
        command: vec!["serve".to_string()],
        port: 8080,
        env: BTreeMap::new(),
        volumes: Vec::new(),
        devices: Vec::new(),
    }
}

fn test_exe() -> PathBuf {
    std::env::current_exe().expect("test executable path")
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(POLL);
    }
}

fn process_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().next()?.chars().next()
}

fn running(pid: u32) -> bool {
    process_state(pid).is_some_and(|state| state != 'Z' && state != 'X')
}

fn sigkill(pid: u32) {
    let pid = libc::pid_t::try_from(pid).expect("pid fits");
    assert!(pid > 1);
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
}

fn processes_with_env(entry: &str) -> Vec<u32> {
    let Ok(listing) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    listing
        .filter_map(Result::ok)
        .filter_map(|item| item.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != std::process::id())
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environ| {
                environ
                    .split(|byte| *byte == 0)
                    .any(|variable| variable == entry.as_bytes())
            })
        })
        .collect()
}

fn open_lock(path: &Path) -> Option<File> {
    OpenOptions::new().read(true).write(true).open(path).ok()
}

fn lockable(path: &Path) -> bool {
    let Some(file) = open_lock(path) else {
        return false;
    };
    let locked = fs4::FileExt::try_lock(&file).is_ok();
    if locked {
        fs4::FileExt::unlock(&file).expect("unlock probe");
    }
    locked
}

struct World {
    temp: TempDir,
    fake: FsRuntime,
    ttl: u64,
}

impl World {
    fn new() -> Self {
        Self::with_ttl(LONG_TTL)
    }

    fn with_ttl(ttl: u64) -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let lock = temp.path().join("lock");
        fs::create_dir(&lock).expect("lock dir");
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o700)).expect("lock dir mode");
        fs::create_dir(temp.path().join("watchdogs")).expect("watchdog records");
        fs::create_dir(temp.path().join("exits")).expect("exit records");
        let fake = FsRuntime::open(temp.path().join("fake")).expect("fake runtime");
        Self { temp, fake, ttl }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn marker(&self) -> String {
        format!("{ROOT_ENV}={}", self.root().display())
    }

    fn lock_file(&self, model: &str, suffix: &str) -> PathBuf {
        self.root()
            .join("lock")
            .join(format!("{}.{suffix}", name_of(model)))
    }

    fn container_id(&self, model: &str) -> Option<String> {
        self.fake.container(&name_of(model)).map(|record| record.id)
    }

    fn events_for(&self, model: &str) -> Vec<FakeEvent> {
        let name = name_of(model);
        self.fake
            .events()
            .into_iter()
            .filter(|event| event.name == name)
            .collect()
    }

    fn count(&self, model: &str, kind: FakeEventKind) -> usize {
        self.events_for(model)
            .iter()
            .filter(|event| event.kind == kind)
            .count()
    }

    fn beats_from(&self, model: &str, pid: u32) -> usize {
        self.events_for(model)
            .iter()
            .filter(|event| event.kind == FakeEventKind::Beat && event.pid == pid)
            .count()
    }

    fn watchdog_spawns(&self, model: &str) -> usize {
        let name = name_of(model);
        fs::read_dir(self.root().join("watchdogs"))
            .expect("watchdog records")
            .filter_map(Result::ok)
            .filter(|entry| fs::read_to_string(entry.path()).is_ok_and(|text| text == name))
            .count()
    }

    fn assert_single_container(&self, model: &str, id: &str) {
        let label = key(model).as_str().to_string();
        let matching: Vec<_> = self
            .fake
            .containers()
            .into_iter()
            .filter(|record| {
                record.name == name_of(model) || record.labels.get(MODEL_LABEL) == Some(&label)
            })
            .collect();
        assert_eq!(matching.len(), 1, "containers for {model}: {matching:?}");
        assert_eq!(matching[0].id, id);
        assert_eq!(matching[0].state, ContainerState::Running);
    }

    fn live_watchdogs(&self, model: &str) -> Vec<u32> {
        let name = name_of(model);
        processes_with_env(&self.marker())
            .into_iter()
            .filter(|pid| {
                fs::read_to_string(self.root().join("watchdogs").join(pid.to_string()))
                    .is_ok_and(|recorded| recorded == name)
            })
            .filter(|pid| running(*pid))
            .collect()
    }

    fn sole_watchdog(&self, model: &str) -> u32 {
        wait_until("exactly one live watchdog", || {
            self.live_watchdogs(model).len() == 1
        });
        let pid = self.live_watchdogs(model)[0];
        assert!(
            !lockable(&self.lock_file(model, "watchdog")),
            "the live watchdog does not hold its lock"
        );
        pid
    }

    fn kill_watchdogs(&self, model: &str) {
        wait_until("every watchdog to die", || {
            let live = self.live_watchdogs(model);
            live.iter().for_each(|pid| sigkill(*pid));
            live.is_empty() && lockable(&self.lock_file(model, "watchdog"))
        });
    }

    fn ctl_free(&self, model: &str) -> bool {
        lockable(&self.lock_file(model, "ctl"))
    }

    fn unheld(&self, model: &str) -> bool {
        let Some(ctl) = open_lock(&self.lock_file(model, "ctl")) else {
            return false;
        };
        if fs4::FileExt::try_lock(&ctl).is_err() {
            return false;
        }
        let unheld = lockable(&self.lock_file(model, "lease"));
        fs4::FileExt::unlock(&ctl).expect("unlock ctl probe");
        unheld
    }

    fn wait_gone(&self, model: &str) {
        wait_until("the container to be gone", || {
            self.container_id(model).is_none()
        });
    }

    fn wait_waiting(&self, op: FakeOp, holder: &mut Holder) {
        let pid = holder.pid();
        wait_until(&format!("holder to block in {op:?}"), || {
            holder.assert_silent();
            self.fake.waiting(op).contains(&pid)
        });
    }

    fn wait_watchdog_exit(&self, pid: u32) -> String {
        let record = self.root().join("exits").join(pid.to_string());
        wait_until("the watchdog to return", || {
            record.exists() && !running(pid)
        });
        fs::read_to_string(record).expect("exit record")
    }

    fn assert_removed_by_watchdog(&self, model: &str, id: &str, watchdog: u32) {
        self.wait_gone(model);
        let events = self.events_for(model);
        assert!(
            events
                .iter()
                .any(|event| event.kind == FakeEventKind::Removed
                    && event.id == id
                    && event.pid == watchdog),
            "watchdog {watchdog} did not remove {id}: {events:?}"
        );
        assert_eq!(self.count(model, FakeEventKind::Expired), 0);
        assert_eq!(self.wait_watchdog_exit(watchdog), "Finished");
        assert!(!self.lock_file(model, "removing").exists());
        wait_until("all locks to be free", || {
            self.unheld(model) && lockable(&self.lock_file(model, "watchdog"))
        });
    }

    fn assert_expired(&self, model: &str, id: &str) {
        self.wait_gone(model);
        let events = self.events_for(model);
        assert!(
            events
                .iter()
                .any(|event| event.kind == FakeEventKind::Expired && event.id == id),
            "{id} did not expire: {events:?}"
        );
        assert_eq!(self.count(model, FakeEventKind::Removed), 0);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let marker = self.marker();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let live: Vec<u32> = processes_with_env(&marker)
                .into_iter()
                .filter(|pid| running(*pid))
                .collect();
            if live.is_empty() || Instant::now() > deadline {
                break;
            }
            live.into_iter().for_each(sigkill);
            std::thread::sleep(POLL);
        }
    }
}

struct Holder {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<String>,
}

impl Holder {
    fn spawn(world: &World) -> Self {
        let mut command = Command::new(test_exe());
        command
            .args(["--exact", "holder_child", "--nocapture"])
            .env(ROOT_ENV, world.root())
            .env(HOLDER_ENV, "1")
            .env(TTL_ENV, world.ttl.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .process_group(0);
        let mut child = command.spawn().expect("spawn holder");
        let stdin = child.stdin.take().expect("holder stdin");
        let stdout = child.stdout.take().expect("holder stdout");
        let (sender, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(at) = line.find(TAG) {
                    if sender.send(line[at + TAG.len()..].to_string()).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            child,
            stdin,
            replies,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, command: &str) {
        writeln!(self.stdin, "{command}").expect("send to holder");
        self.stdin.flush().expect("flush to holder");
    }

    fn reply(&mut self) -> Vec<String> {
        let line = match self.replies.recv_timeout(REPLY_PATIENCE) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => panic!("holder {} did not answer", self.pid()),
            Err(RecvTimeoutError::Disconnected) => panic!("holder {} died", self.pid()),
        };
        assert!(
            !line.starts_with("error ") && !line.starts_with("panic "),
            "holder {}: {line}",
            self.pid()
        );
        line.split_whitespace().map(str::to_string).collect()
    }

    fn assert_silent(&mut self) {
        match self.replies.try_recv() {
            Ok(line) => panic!("holder {} answered too early: {line}", self.pid()),
            Err(mpsc::TryRecvError::Disconnected) => panic!("holder {} died", self.pid()),
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn acquired(&mut self) -> String {
        let words = self.reply();
        assert_eq!(words[0], "acquired", "{words:?}");
        words[1].clone()
    }

    fn acquire(&mut self, slot: u32, model: &str) -> String {
        self.send(&format!("acquire {slot} {model}"));
        self.acquired()
    }

    fn release(&mut self, slot: u32) -> String {
        self.send(&format!("release {slot}"));
        let words = self.reply();
        assert_eq!(words[0], "released", "{words:?}");
        words[1].clone()
    }

    fn release_last(&mut self, slot: u32) {
        let released = self.release(slot);
        assert!(
            released == "Stopped" || released == "AlreadyAbsent",
            "last release gave {released}"
        );
    }

    fn ping(&mut self) {
        self.send("ping");
        assert_eq!(self.reply(), ["pong"]);
    }

    fn fork(&mut self) -> u32 {
        self.send("fork");
        let words = self.reply();
        assert_eq!(words[0], "forked", "{words:?}");
        words[1].parse().expect("forked pid")
    }

    fn drop_lease(&mut self, slot: u32) {
        self.send(&format!("drop {slot}"));
        assert_eq!(self.reply()[0], "dropped");
    }

    fn assert_holds(&mut self, slot: u32, id: &str) {
        self.send(&format!("check {slot}"));
        assert_eq!(
            self.reply(),
            ["checked", "false", id],
            "holder lost its lease"
        );
    }

    fn kill(&mut self) {
        self.child.kill().expect("kill holder");
        self.reap();
    }

    fn kill_group(&mut self) {
        let group = libc::pid_t::try_from(self.pid()).expect("pid fits");
        assert!(group > 1);
        assert_eq!(unsafe { libc::kill(-group, libc::SIGKILL) }, 0);
        self.reap();
    }

    fn reap(&mut self) -> ExitStatus {
        let mut status = None;
        wait_until("the holder to be reaped", || {
            status = self.child.try_wait().expect("wait for holder");
            status.is_some()
        });
        status.expect("holder status")
    }

    fn exit_without_release(&mut self) {
        self.send("exit");
        assert!(self.reap().success());
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn die_with_parent() {
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) },
        0
    );
}

fn die_after_lifetime(root: PathBuf) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + CHILD_LIFETIME;
        while Instant::now() < deadline && root.exists() {
            std::thread::sleep(Duration::from_millis(100));
        }
        std::process::exit(3);
    });
}

fn answer(text: &str) {
    println!("\n{TAG}{}", text.replace('\n', " "));
    std::io::stdout().flush().expect("flush reply");
}

fn build_leaser(root: &Path, ttl: u64) -> Result<ModelLeaser, LifecycleError> {
    let runtime = Arc::new(FsRuntime::open(root.join("fake"))?);
    let watchdog = ProcessSpawner::new(
        test_exe(),
        ["--exact", "watchdog_child", "--nocapture", "--"]
            .map(str::to_string)
            .to_vec(),
    );
    ModelLeaser::new(
        LockDomain::open(&root.join("lock"))?,
        config(ttl),
        runtime.clone(),
        runtime,
        Arc::new(watchdog),
        Arc::new(Clock::new()),
    )
}

fn holder_command(
    words: &[&str],
    root: &Path,
    ttl: u64,
    leaser: &mut Option<ModelLeaser>,
    leases: &mut BTreeMap<String, ModelLease>,
) -> String {
    match words {
        ["acquire", slot, model] => {
            if leaser.is_none() {
                match build_leaser(root, ttl) {
                    Ok(built) => *leaser = Some(built),
                    Err(error) => return format!("error {error:?}"),
                }
            }
            match leaser.as_ref().expect("leaser").acquire(&spec(model)) {
                Ok(lease) => {
                    let id = lease.container_id().to_string();
                    leases.insert((*slot).to_string(), lease);
                    format!("acquired {id}")
                }
                Err(error) => format!("error {error:?}"),
            }
        }
        ["release", slot] => match leases.remove(*slot).expect("known slot").release() {
            Ok(released) => format!("released {released:?}"),
            Err(error) => format!("error {error:?}"),
        },
        ["ping"] => "pong".to_string(),
        ["fork"] => match Command::new("sleep")
            .arg("200")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => format!("forked {}", child.id()),
            Err(error) => format!("error {error:?}"),
        },
        ["drop", slot] => {
            leases.remove(*slot).expect("known slot");
            "dropped".to_string()
        }
        ["check", slot] => {
            let lease = leases.get(*slot).expect("known slot");
            format!("checked {} {}", lease.is_lost(), lease.container_id())
        }
        other => format!("error unknown command {other:?}"),
    }
}

#[test]
fn holder_child() {
    if std::env::var_os(HOLDER_ENV).is_none() {
        return;
    }
    let root = PathBuf::from(std::env::var_os(ROOT_ENV).expect("root"));
    let ttl: u64 = std::env::var(TTL_ENV)
        .expect("ttl")
        .parse()
        .expect("ttl number");
    die_with_parent();
    die_after_lifetime(root.clone());
    let mut leaser = None;
    let mut leases = BTreeMap::new();
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("command line");
        let words: Vec<&str> = line.split_whitespace().collect();
        if words == ["exit"] {
            std::process::exit(0);
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            holder_command(&words, &root, ttl, &mut leaser, &mut leases)
        }));
        match outcome {
            Ok(text) => answer(&text),
            Err(payload) => {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                answer(&format!("panic {message}"));
            }
        }
    }
    std::process::exit(0);
}

#[test]
fn watchdog_child() {
    let Some(root) = std::env::var_os(ROOT_ENV).map(PathBuf::from) else {
        return;
    };
    let args: Vec<String> = std::env::args()
        .skip_while(|arg| arg != "--")
        .skip(1)
        .collect();
    if args.is_empty() {
        return;
    }
    unsafe { harness::model_lifecycle::detach_watchdog() };
    die_after_lifetime(root.clone());
    let request = WatchdogRequest::from_args(&args).expect("watchdog arguments");
    let pid = std::process::id().to_string();
    fs::write(
        root.join("watchdogs").join(&pid),
        request.model.container_name(),
    )
    .expect("record watchdog");
    let runtime = FsRuntime::open(root.join("fake")).expect("fake runtime");
    let result = run_watchdog(&request, &runtime, &Clock::new(), &mut || {
        let mut out = std::io::stdout();
        write!(out, "\n{WATCHDOG_READY}\n").expect("report ready");
        out.flush().expect("flush ready");
        let null = OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .expect("open null");
        assert!(unsafe { libc::dup2(null.as_raw_fd(), 1) } >= 0);
    });
    let (text, code) = match result {
        Ok(exit) => (format!("{exit:?}"), 0),
        Err(error) => (format!("{error:?}"), 1),
    };
    let staged = root.join("exits").join(format!("{pid}.tmp"));
    fs::write(&staged, text).expect("stage exit");
    fs::rename(staged, root.join("exits").join(pid)).expect("record exit");
    std::process::exit(code);
}

#[test]
fn c27_sigkill_before_run_frees_the_locks_and_the_next_acquire_creates_one_container() {
    let world = World::new();
    let mut bystander = Holder::spawn(&world);
    let other = bystander.acquire(0, MODEL_B);
    let mut victim = Holder::spawn(&world);
    world.fake.pause(FakeOp::Run);
    victim.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Run, &mut victim);
    assert!(!world.ctl_free(MODEL_A), "ctl is not held before run");
    assert!(
        !lockable(&world.lock_file(MODEL_A, "lease")),
        "lease is not held before run"
    );
    victim.kill();
    world.fake.resume(FakeOp::Run);
    wait_until("the dead holder's locks to be free", || {
        world.unheld(MODEL_A)
    });

    let mut next = Holder::spawn(&world);
    let id = next.acquire(0, MODEL_A);
    world.assert_single_container(MODEL_A, &id);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 1);
    bystander.assert_holds(0, &other);
    world.assert_single_container(MODEL_B, &other);
    assert_eq!(world.count(MODEL_B, FakeEventKind::Removed), 0);
}

#[test]
fn c27_sigkill_before_the_health_probe_keeps_the_other_holders_container() {
    let world = World::new();
    let mut keeper = Holder::spawn(&world);
    let id = keeper.acquire(0, MODEL_A);
    let mut victim = Holder::spawn(&world);
    world.fake.pause(FakeOp::Probe);
    victim.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Probe, &mut victim);
    assert!(!world.ctl_free(MODEL_A));
    victim.kill();
    world.fake.resume(FakeOp::Probe);
    wait_until("ctl to be free", || world.ctl_free(MODEL_A));

    keeper.assert_holds(0, &id);
    let mut next = Holder::spawn(&world);
    assert_eq!(next.acquire(0, MODEL_A), id);
    world.assert_single_container(MODEL_A, &id);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 1);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Removed), 0);
}

#[test]
fn c27_sigkill_of_a_sole_holder_before_the_health_probe_does_not_wedge_the_model() {
    let world = World::new();
    let mut victim = Holder::spawn(&world);
    world.fake.pause(FakeOp::Probe);
    victim.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Probe, &mut victim);
    assert!(world.container_id(MODEL_A).is_some());
    victim.kill();
    world.fake.resume(FakeOp::Probe);

    let mut next = Holder::spawn(&world);
    let id = next.acquire(0, MODEL_A);
    world.assert_single_container(MODEL_A, &id);
    next.assert_holds(0, &id);
}

#[test]
fn c27_sigkill_while_holding_leaves_the_other_holders_theirs() {
    let world = World::new();
    let mut first = Holder::spawn(&world);
    let mut second = Holder::spawn(&world);
    let mut third = Holder::spawn(&world);
    let id = first.acquire(0, MODEL_A);
    assert_eq!(second.acquire(0, MODEL_A), id);
    assert_eq!(third.acquire(0, MODEL_A), id);
    let watchdog = world.sole_watchdog(MODEL_A);
    second.kill();

    let beats = world.beats_from(MODEL_A, watchdog);
    wait_until("the watchdog to keep beating for the survivors", || {
        world.beats_from(MODEL_A, watchdog) >= beats + 3
    });
    first.assert_holds(0, &id);
    third.assert_holds(0, &id);
    let mut next = Holder::spawn(&world);
    assert_eq!(next.acquire(0, MODEL_A), id);
    assert_eq!(first.release(0), "StillHeld");
    assert_eq!(third.release(0), "StillHeld");
    next.release_last(0);
    assert!(world.container_id(MODEL_A).is_none());
    assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 1);
}

#[test]
fn c27_sigkill_of_a_sole_holder_then_an_immediate_acquire_yields_exactly_one_container() {
    let world = World::new();
    let mut victim = Holder::spawn(&world);
    victim.acquire(0, MODEL_A);
    let mut next = Holder::spawn(&world);
    victim.kill();
    let id = next.acquire(0, MODEL_A);
    world.assert_single_container(MODEL_A, &id);
    next.assert_holds(0, &id);
    next.release_last(0);
    assert!(world.fake.containers().is_empty());
}

#[test]
fn c27_sigkill_before_remove_leaves_a_record_that_the_next_acquire_completes() {
    let world = World::new();
    let mut bystander = Holder::spawn(&world);
    let other = bystander.acquire(0, MODEL_B);
    let mut victim = Holder::spawn(&world);
    let id = victim.acquire(0, MODEL_A);
    world.sole_watchdog(MODEL_A);
    world.kill_watchdogs(MODEL_A);
    world.fake.pause(FakeOp::Remove);
    victim.send("release 0");
    world.wait_waiting(FakeOp::Remove, &mut victim);
    assert!(!world.ctl_free(MODEL_A));
    let record = fs::read_to_string(world.lock_file(MODEL_A, "removing")).expect("removal record");
    assert!(record.contains(&id), "record {record:?} does not name {id}");
    victim.kill();
    world.fake.resume(FakeOp::Remove);
    wait_until("the dead holder's locks to be free", || {
        world.unheld(MODEL_A)
    });

    let mut next = Holder::spawn(&world);
    let replacement = next.acquire(0, MODEL_A);
    assert_ne!(replacement, id, "a recorded ID was adopted");
    world.assert_single_container(MODEL_A, &replacement);
    assert!(!world.lock_file(MODEL_A, "removing").exists());
    bystander.assert_holds(0, &other);
    world.assert_single_container(MODEL_B, &other);
}

#[test]
fn c27_sigkill_early_in_an_acquire_does_not_wedge_the_model() {
    for op in [FakeOp::StoreIdentity, FakeOp::Inspect] {
        let world = World::new();
        let mut bystander = Holder::spawn(&world);
        let other = bystander.acquire(0, MODEL_B);
        let mut victim = Holder::spawn(&world);
        world.fake.pause(op);
        victim.send(&format!("acquire 0 {MODEL_A}"));
        world.wait_waiting(op, &mut victim);
        victim.kill();
        world.fake.resume(op);

        let mut next = Holder::spawn(&world);
        let id = next.acquire(0, MODEL_A);
        world.assert_single_container(MODEL_A, &id);
        assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 1, "{op:?}");
        next.release_last(0);
        assert!(world.container_id(MODEL_A).is_none(), "{op:?}");
        bystander.assert_holds(0, &other);
        world.assert_single_container(MODEL_B, &other);
    }
}

#[test]
fn c27_sigkill_before_the_remove_inside_an_acquire_is_completed_by_the_next_one() {
    let world = World::new();
    let mut first = Holder::spawn(&world);
    let stale = first.acquire(0, MODEL_A);
    world.sole_watchdog(MODEL_A);
    world.kill_watchdogs(MODEL_A);
    first.kill();
    world
        .fake
        .set_state(&name_of(MODEL_A), ContainerState::Stopped);
    let mut victim = Holder::spawn(&world);
    world.fake.pause(FakeOp::Remove);
    victim.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Remove, &mut victim);
    let record = fs::read_to_string(world.lock_file(MODEL_A, "removing")).expect("removal record");
    assert!(record.contains(&stale), "{record:?} does not name {stale}");
    victim.kill();
    world.fake.resume(FakeOp::Remove);

    let mut next = Holder::spawn(&world);
    let id = next.acquire(0, MODEL_A);
    assert_ne!(id, stale);
    world.assert_single_container(MODEL_A, &id);
    assert!(!world.lock_file(MODEL_A, "removing").exists());
    next.assert_holds(0, &id);
}

#[test]
fn c27_sigkill_frees_the_lease_even_when_a_child_of_the_holder_lives_on() {
    let world = World::new();
    let mut holder = Holder::spawn(&world);
    let id = holder.acquire(0, MODEL_A);
    let watchdog = world.sole_watchdog(MODEL_A);
    let child = holder.fork();
    holder.kill();
    assert!(running(child), "the holder's child did not outlive it");
    world.assert_removed_by_watchdog(MODEL_A, &id, watchdog);
    assert!(
        running(child),
        "the holder's child did not outlive the check"
    );
}

#[test]
fn c28_watchdog_removes_the_container_after_the_last_holder_is_sigkilled() {
    let world = World::new();
    let mut holder = Holder::spawn(&world);
    let id = holder.acquire(0, MODEL_A);
    let watchdog = world.sole_watchdog(MODEL_A);
    holder.kill();
    world.assert_removed_by_watchdog(MODEL_A, &id, watchdog);
}

#[test]
fn c28_watchdog_removes_the_container_after_the_last_holder_exits_without_release() {
    let world = World::new();
    let mut holder = Holder::spawn(&world);
    let id = holder.acquire(0, MODEL_A);
    let watchdog = world.sole_watchdog(MODEL_A);
    holder.exit_without_release();
    world.assert_removed_by_watchdog(MODEL_A, &id, watchdog);
}

#[test]
fn c28_watchdog_survives_a_kill_of_the_holders_whole_process_group() {
    let world = World::new();
    let mut holder = Holder::spawn(&world);
    let id = holder.acquire(0, MODEL_A);
    let watchdog = world.sole_watchdog(MODEL_A);
    holder.kill_group();
    world.assert_removed_by_watchdog(MODEL_A, &id, watchdog);
}

#[test]
fn c28_watchdog_waits_for_the_last_of_several_holders() {
    let world = World::new();
    let mut first = Holder::spawn(&world);
    let mut second = Holder::spawn(&world);
    let id = first.acquire(0, MODEL_A);
    assert_eq!(second.acquire(0, MODEL_A), id);
    let watchdog = world.sole_watchdog(MODEL_A);
    first.kill();
    let beats = world.beats_from(MODEL_A, watchdog);
    wait_until("the watchdog to beat for the survivor", || {
        world.beats_from(MODEL_A, watchdog) >= beats + 3
    });
    world.assert_single_container(MODEL_A, &id);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Removed), 0);
    second.exit_without_release();
    world.assert_removed_by_watchdog(MODEL_A, &id, watchdog);
}

#[test]
fn c28_watchdogs_remove_every_model_of_a_holder_that_dies_and_no_other() {
    let world = World::new();
    let mut doomed = Holder::spawn(&world);
    let mut survivor = Holder::spawn(&world);
    let alpha = doomed.acquire(0, MODEL_A);
    let beta = doomed.acquire(1, MODEL_B);
    assert_ne!(alpha, beta);
    assert_eq!(survivor.acquire(0, MODEL_B), beta);
    let alpha_watchdog = world.sole_watchdog(MODEL_A);
    let beta_watchdog = world.sole_watchdog(MODEL_B);
    doomed.kill();
    world.assert_removed_by_watchdog(MODEL_A, &alpha, alpha_watchdog);
    survivor.assert_holds(0, &beta);
    world.assert_single_container(MODEL_B, &beta);
    survivor.kill();
    world.assert_removed_by_watchdog(MODEL_B, &beta, beta_watchdog);
}

#[test]
fn c28_watchdog_removes_a_container_whose_holder_died_before_it_was_ready() {
    let world = World::new();
    let mut victim = Holder::spawn(&world);
    world.fake.pause(FakeOp::Probe);
    victim.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Probe, &mut victim);
    let id = world.container_id(MODEL_A).expect("container was run");
    let watchdog = world.sole_watchdog(MODEL_A);
    victim.kill();
    world.fake.resume(FakeOp::Probe);
    world.assert_removed_by_watchdog(MODEL_A, &id, watchdog);
}

#[test]
fn c29_container_stops_on_its_own_after_holders_and_watchdog_are_sigkilled() {
    let world = World::with_ttl(20);
    let mut first = Holder::spawn(&world);
    let mut second = Holder::spawn(&world);
    let id = first.acquire(0, MODEL_A);
    assert_eq!(second.acquire(0, MODEL_A), id);
    std::thread::sleep(Duration::from_secs(22));
    world.assert_single_container(MODEL_A, &id);
    first.assert_holds(0, &id);
    world.sole_watchdog(MODEL_A);
    world.kill_watchdogs(MODEL_A);
    first.kill();
    second.kill();
    world.assert_expired(MODEL_A, &id);
    assert!(world.live_watchdogs(MODEL_A).is_empty());
}

#[test]
fn c29_container_of_a_holder_killed_during_startup_stops_without_any_nanna_process() {
    let world = World::with_ttl(20);
    let mut victim = Holder::spawn(&world);
    world.fake.pause(FakeOp::Probe);
    victim.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Probe, &mut victim);
    let id = world.container_id(MODEL_A).expect("container was run");
    world.kill_watchdogs(MODEL_A);
    victim.kill();
    world.fake.resume(FakeOp::Probe);
    world.assert_expired(MODEL_A, &id);
}

fn die_before_run(world: &World) {
    let mut creator = Holder::spawn(world);
    world.fake.pause(FakeOp::Run);
    creator.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Run, &mut creator);
    creator.kill();
}

fn planned_launch(world: &World) -> Launch {
    let domain = LockDomain::open(&world.root().join("lock")).expect("lock domain");
    Launch::plan(&domain, &spec(MODEL_A), &config(world.ttl)).expect("launch plan")
}

fn late_run(world: &World) -> String {
    let launch = planned_launch(world);
    world.fake.resume(FakeOp::Run);
    world.fake.run(&launch).expect("late run");
    world
        .events_for(MODEL_A)
        .into_iter()
        .find(|event| event.kind == FakeEventKind::Ran)
        .expect("late run is logged")
        .id
}

#[test]
fn c30_late_container_is_adopted_by_the_next_acquire() {
    let world = World::new();
    die_before_run(&world);
    world.kill_watchdogs(MODEL_A);
    let id = late_run(&world);
    world.assert_single_container(MODEL_A, &id);
    let mut next = Holder::spawn(&world);
    assert_eq!(next.acquire(0, MODEL_A), id);
    world.assert_single_container(MODEL_A, &id);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 1);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Removed), 0);
    world.sole_watchdog(MODEL_A);
    next.release_last(0);
    assert!(world.fake.containers().is_empty());
}

#[test]
fn c30_late_container_that_nobody_adopts_expires() {
    let world = World::with_ttl(3);
    die_before_run(&world);
    world.kill_watchdogs(MODEL_A);
    let id = late_run(&world);
    world.assert_expired(MODEL_A, &id);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 1);
}

#[test]
fn c30_late_container_with_a_possibly_surviving_watchdog_still_stops() {
    let world = World::with_ttl(5);
    die_before_run(&world);
    let id = late_run(&world);
    world.wait_gone(MODEL_A);
    let ends: Vec<_> = world
        .events_for(MODEL_A)
        .into_iter()
        .filter(|event| matches!(event.kind, FakeEventKind::Removed | FakeEventKind::Expired))
        .collect();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0].id, id);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 1);
}

#[test]
fn c30_container_appearing_during_the_next_acquire_is_adopted_without_a_second_one() {
    let world = World::new();
    die_before_run(&world);
    let mut next = Holder::spawn(&world);
    next.send(&format!("acquire 0 {MODEL_A}"));
    world.wait_waiting(FakeOp::Run, &mut next);
    let launch = planned_launch(&world);
    let id = world
        .fake
        .insert(&launch.name, launch.labels, ContainerState::Running);
    world.fake.resume(FakeOp::Run);
    assert_eq!(next.acquired(), id);
    world.assert_single_container(MODEL_A, &id);
    assert_eq!(world.count(MODEL_A, FakeEventKind::Ran), 0);
}

#[test]
fn c31_dead_watchdog_is_replaced_by_the_next_acquire_and_the_replacement_works() {
    let world = World::new();
    let mut first = Holder::spawn(&world);
    let id = first.acquire(0, MODEL_A);
    let original = world.sole_watchdog(MODEL_A);
    world.kill_watchdogs(MODEL_A);
    let mut second = Holder::spawn(&world);
    assert_eq!(second.acquire(0, MODEL_A), id);
    let replacement = world.sole_watchdog(MODEL_A);
    assert_ne!(replacement, original);
    assert_eq!(world.watchdog_spawns(MODEL_A), 2);
    first.kill();
    second.kill();
    world.assert_removed_by_watchdog(MODEL_A, &id, replacement);
}

#[test]
fn c31_the_same_holder_replaces_a_dead_watchdog_on_its_next_acquire() {
    let world = World::new();
    let mut holder = Holder::spawn(&world);
    let id = holder.acquire(0, MODEL_A);
    let mut previous = world.sole_watchdog(MODEL_A);
    for slot in 1..4 {
        world.kill_watchdogs(MODEL_A);
        assert_eq!(holder.acquire(slot, MODEL_A), id);
        let replacement = world.sole_watchdog(MODEL_A);
        assert_ne!(replacement, previous);
        assert_eq!(
            world.watchdog_spawns(MODEL_A),
            usize::try_from(slot).expect("slot fits") + 1
        );
        previous = replacement;
    }
}

#[test]
fn c31_a_live_watchdog_is_not_duplicated_by_further_acquires() {
    let world = World::new();
    let mut first = Holder::spawn(&world);
    let mut second = Holder::spawn(&world);
    let id = first.acquire(0, MODEL_A);
    let watchdog = world.sole_watchdog(MODEL_A);
    assert_eq!(second.acquire(0, MODEL_A), id);
    assert_eq!(second.acquire(1, MODEL_A), id);
    assert_eq!(world.live_watchdogs(MODEL_A), [watchdog]);
    assert_eq!(
        world.watchdog_spawns(MODEL_A),
        1,
        "a watchdog was spawned while one held the lock"
    );
}

#[test]
fn c31_concurrent_acquires_after_a_watchdog_death_leave_exactly_one() {
    let world = World::new();
    let mut first = Holder::spawn(&world);
    let id = first.acquire(0, MODEL_A);
    let original = world.sole_watchdog(MODEL_A);
    world.kill_watchdogs(MODEL_A);
    let mut others: Vec<Holder> = (0..4).map(|_| Holder::spawn(&world)).collect();
    for holder in &mut others {
        holder.send(&format!("acquire 0 {MODEL_A}"));
    }
    for holder in &mut others {
        assert_eq!(holder.acquired(), id);
    }
    assert_ne!(world.sole_watchdog(MODEL_A), original);
    assert_eq!(world.watchdog_spawns(MODEL_A), 2);
    world.assert_single_container(MODEL_A, &id);
}

#[test]
fn c31_orphaned_container_is_adopted_with_a_new_watchdog() {
    let world = World::new();
    let mut doomed = Holder::spawn(&world);
    let id = doomed.acquire(0, MODEL_A);
    let original = world.sole_watchdog(MODEL_A);
    world.kill_watchdogs(MODEL_A);
    doomed.kill();
    world.assert_single_container(MODEL_A, &id);
    let mut next = Holder::spawn(&world);
    assert_eq!(next.acquire(0, MODEL_A), id);
    let replacement = world.sole_watchdog(MODEL_A);
    assert_ne!(replacement, original);
    next.exit_without_release();
    world.assert_removed_by_watchdog(MODEL_A, &id, replacement);
}

#[test]
fn c31_replacement_watchdog_collects_what_a_dropped_lease_leaves_behind() {
    let world = World::new();
    let mut holder = Holder::spawn(&world);
    let id = holder.acquire(0, MODEL_A);
    world.sole_watchdog(MODEL_A);
    world.kill_watchdogs(MODEL_A);
    assert_eq!(holder.acquire(1, MODEL_A), id);
    let replacement = world.sole_watchdog(MODEL_A);
    holder.drop_lease(0);
    holder.drop_lease(1);
    world.assert_removed_by_watchdog(MODEL_A, &id, replacement);
}

struct Script {
    temp: TempDir,
}

impl Script {
    fn new() -> Self {
        Self {
            temp: tempfile::tempdir().expect("script dir"),
        }
    }

    fn dir(&self) -> &Path {
        self.temp.path()
    }

    fn spawner(&self, body: &str) -> ProcessSpawner {
        script_spawner(self.dir(), body)
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.dir().join(file))
            .unwrap_or_else(|error| panic!("script file {file}: {error}"))
    }

    fn pid(&self) -> u32 {
        self.read("pid").trim().parse().expect("script pid")
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let Ok(pid) = fs::read_to_string(self.dir().join("pid")) else {
            return;
        };
        let Ok(pid) = pid.trim().parse::<u32>() else {
            return;
        };
        let needle = self.dir().to_string_lossy().into_owned();
        let ours = fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|cmdline| String::from_utf8_lossy(&cmdline).contains(&needle));
        if ours {
            sigkill(pid);
        }
    }
}

const HOLD: &str = "i=0; while [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done";

fn script_spawner(dir: &Path, body: &str) -> ProcessSpawner {
    ProcessSpawner::new(
        PathBuf::from("/bin/sh"),
        vec![
            "-c".to_string(),
            format!("out=$1; shift; echo $$ > \"$out/pid\"; {body}"),
            "nanna-test-watchdog".to_string(),
            dir.to_str().expect("utf-8 temp dir").to_string(),
            "prefix-tail".to_string(),
        ],
    )
}

fn ready_then_hold() -> String {
    format!("printf '%s\\n' {WATCHDOG_READY}; {HOLD}")
}

fn request(start_timeout: Duration) -> WatchdogRequest {
    let mut config = config(LONG_TTL);
    config.watchdog_start_timeout = start_timeout;
    WatchdogRequest {
        lock_dir: PathBuf::from("/nonexistent/nanna crash=test/lock"),
        model: key(MODEL_A),
        config,
    }
}

fn spawn_within(spawner: ProcessSpawner, request: WatchdogRequest) -> Result<(), LifecycleError> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(catch_unwind(AssertUnwindSafe(|| spawner.spawn(&request))));
    });
    match receiver.recv_timeout(PATIENCE) {
        Ok(Ok(result)) => result,
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(error) => panic!("spawn did not return: {error}"),
    }
}

#[test]
fn c32_spawner_runs_prefix_and_request_args_detached_and_returns_at_the_ready_line() {
    let script = Script::new();
    let (head, tail) = WATCHDOG_READY.split_at(WATCHDOG_READY.len() / 2);
    let body = format!(
        "readlink /proc/$$/fd/0 > \"$out/fd0\"; \
         readlink /proc/$$/fd/2 > \"$out/fd2\"; \
         readlink /proc/$$/cwd > \"$out/cwd\"; \
         printf '%s\\0' \"$@\" > \"$out/args\"; \
         echo noise; echo 'x{WATCHDOG_READY}'; \
         printf '%s' '{head}'; sleep 0.3; printf '%s\\n' '{tail}'; {HOLD}"
    );
    let request = request(Duration::from_secs(600));
    spawn_within(script.spawner(&body), request.clone()).expect("spawn succeeds");

    let pid = script.pid();
    assert!(running(pid), "spawn waited for the watchdog to exit");
    assert_eq!(script.read("fd0").trim(), "/dev/null");
    assert_eq!(script.read("fd2").trim(), "/dev/null");
    assert_eq!(script.read("cwd").trim(), "/");
    let args = script.read("args");
    let mut args: Vec<String> = args
        .strip_suffix('\0')
        .expect("terminated args")
        .split('\0')
        .map(str::to_string)
        .collect();
    assert_eq!(args.remove(0), "prefix-tail");
    assert_eq!(
        WatchdogRequest::from_args(&args).expect("passed args parse"),
        request
    );
}

#[test]
fn c32_lines_that_only_resemble_the_ready_line_do_not_count() {
    let script = Script::new();
    let body = format!(
        "echo 'x{WATCHDOG_READY}'; echo '{WATCHDOG_READY}x'; echo '{WATCHDOG_READY} now'; \
         echo 'not {WATCHDOG_READY}'; echo ' {WATCHDOG_READY}'; echo '{WATCHDOG_READY} '; \
         exit 0"
    );
    let result = spawn_within(script.spawner(&body), request(Duration::from_secs(120)));
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn c32_exit_without_ready_fails_without_waiting_for_the_start_timeout() {
    for status in [0, 7] {
        let script = Script::new();
        let result = spawn_within(
            script.spawner(&format!("exit {status}")),
            request(Duration::from_secs(600)),
        );
        assert!(result.is_err(), "exit {status}: {result:?}");
        assert!(script.dir().join("pid").exists(), "the program never ran");
    }
}

fn assert_timed_out_and_killed(body: &str, timeout: Duration) {
    let script = Script::new();
    let started = Instant::now();
    let result = spawn_within(script.spawner(body), request(timeout));
    assert!(result.is_err(), "{result:?}");
    assert!(started.elapsed() >= timeout, "failed before the timeout");
    let pid = script.pid();
    wait_until("the timed out child to be killed", || !running(pid));
}

#[test]
fn c32_silent_child_is_killed_at_the_start_timeout() {
    assert_timed_out_and_killed(HOLD, Duration::from_secs(15));
}

#[test]
fn c32_chatty_child_that_never_reports_ready_is_killed_at_the_start_timeout() {
    assert_timed_out_and_killed(
        "i=0; while [ $i -lt 1200 ]; do echo chatter; sleep 0.1; i=$((i+1)); done",
        Duration::from_secs(8),
    );
}

#[test]
fn c32_ready_token_without_a_line_end_from_a_living_child_is_not_ready() {
    assert_timed_out_and_killed(
        &format!("printf '%s' {WATCHDOG_READY}; {HOLD}"),
        Duration::from_secs(8),
    );
}

struct Grandchild<'a>(&'a Script);

impl Drop for Grandchild<'_> {
    fn drop(&mut self) {
        let pid = fs::read_to_string(self.0.dir().join("grandchild"))
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if let Some(pid) = pid {
            let ours = fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|cmdline| cmdline.starts_with(b"sleep\x00137"));
            if ours {
                sigkill(pid);
            }
        }
    }
}

#[test]
fn c32_exit_without_ready_fails_even_while_a_grandchild_keeps_stdout_open() {
    let script = Script::new();
    let _grandchild = Grandchild(&script);
    let result = spawn_within(
        script.spawner("sleep 137 & echo $! > \"$out/grandchild\"; exit 3"),
        request(Duration::from_secs(600)),
    );
    assert!(result.is_err(), "{result:?}");
    assert!(script.dir().join("grandchild").exists());
}

#[test]
fn c32_missing_program_is_an_error() {
    let spawner = ProcessSpawner::new(PathBuf::from("/nonexistent/nanna-watchdog"), Vec::new());
    let result = spawn_within(spawner, request(Duration::from_secs(30)));
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn c32_finished_watchdog_is_reaped_in_the_background() {
    let script = Script::new();
    let body = format!("printf '%s\\n' {WATCHDOG_READY}; sleep 0.2; exit 0");
    spawn_within(script.spawner(&body), request(Duration::from_secs(30))).expect("spawn succeeds");
    let pid = script.pid();
    wait_until("the exited watchdog to be reaped", || {
        process_state(pid).is_none()
    });
}

#[test]
fn c32_stdout_pipe_is_dropped_after_the_ready_line() {
    let script = Script::new();
    let body = format!(
        "trap '' PIPE; printf '%s\\n' {WATCHDOG_READY}; i=0; \
         while [ $i -lt 600 ]; do \
         if ! echo after-ready; then : > \"$out/pipe-closed\"; break; fi; \
         sleep 0.05; i=$((i+1)); done; {HOLD}"
    );
    spawn_within(script.spawner(&body), request(Duration::from_secs(30))).expect("spawn succeeds");
    wait_until("writes to the dropped pipe to fail", || {
        script.dir().join("pipe-closed").exists()
    });
    assert!(running(script.pid()));
}

#[test]
fn spawner_child() {
    if let Some(dir) = std::env::var_os(SPAWN_ENV).map(PathBuf::from) {
        die_after_lifetime(dir.clone());
        let body = format!(
            "readlink /proc/$$/fd/0 > \"$out/fd0\"; \
             readlink /proc/$$/fd/2 > \"$out/fd2\"; \
             readlink /proc/$$/cwd > \"$out/cwd\"; {}",
            ready_then_hold()
        );
        script_spawner(&dir, &body)
            .spawn(&request(Duration::from_secs(30)))
            .expect("spawn from child");
        println!("spawn-returned");
    }
    if std::env::var_os(SELF_EXE_ENV).is_some() {
        ProcessSpawner::current_exe()
            .spawn(&request(Duration::from_secs(30)))
            .expect("spawn current exe");
        println!("spawn-returned");
    }
}

struct Reaped(Child);

impl Reaped {
    fn wait(&mut self) -> ExitStatus {
        let mut status = None;
        wait_until("the child to exit", || {
            status = self.0.try_wait().expect("wait for child");
            status.is_some()
        });
        status.expect("child status")
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn drain(mut stream: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if stream.read_to_end(&mut bytes).is_ok() {
            let _ = sender.send(bytes);
        }
    });
    receiver
}

fn to_eof(receiver: &Receiver<Vec<u8>>, what: &str) -> String {
    let bytes = receiver
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|error| panic!("{what} did not reach EOF: {error}"));
    String::from_utf8_lossy(&bytes).into_owned()
}

fn run_spawner_child(variable: &str, value: &Path) -> (Reaped, String, String) {
    let mut child = Reaped(
        Command::new(test_exe())
            .args(["--exact", "spawner_child", "--nocapture"])
            .env(variable, value)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the spawning process"),
    );
    let stdout = drain(child.0.stdout.take().expect("stdout"));
    let stderr = drain(child.0.stderr.take().expect("stderr"));
    let stdout = to_eof(&stdout, "stdout of the spawning process");
    let stderr = to_eof(&stderr, "stderr of the spawning process");
    (child, stdout, stderr)
}

#[test]
fn c32_spawning_process_streams_reach_eof_while_the_watchdog_lives() {
    let script = Script::new();
    let (mut child, stdout, stderr) = run_spawner_child(SPAWN_ENV, script.dir());
    let status = child.wait();
    assert!(status.success(), "{status}: {stdout}\n{stderr}");
    assert!(stdout.contains("spawn-returned"), "{stdout}");
    assert!(
        running(script.pid()),
        "the watchdog did not outlive the check"
    );
    assert_eq!(script.read("fd0").trim(), "/dev/null");
    assert_eq!(script.read("fd2").trim(), "/dev/null");
    assert_eq!(script.read("cwd").trim(), "/");
}

#[test]
fn c33_current_exe_runs_proc_self_exe_with_the_hidden_subcommand() {
    let temp = tempfile::tempdir().expect("temp dir");
    let record = temp.path().join("argv");
    let (mut child, stdout, stderr) = run_spawner_child(SELF_EXE_ENV, &record);
    let status = child.wait();
    assert!(status.success(), "{status}: {stdout}\n{stderr}");
    let raw = fs::read(record).expect("the subcommand was run");
    let mut argv: Vec<String> = raw
        .strip_suffix(&[0])
        .expect("terminated argv")
        .split(|byte| *byte == 0)
        .map(|arg| String::from_utf8(arg.to_vec()).expect("utf-8 arg"))
        .collect();
    assert_eq!(argv.remove(0), "/proc/self/exe");
    assert_eq!(argv.remove(0), "__model-watchdog");
    assert_eq!(
        WatchdogRequest::from_args(&argv).expect("passed args parse"),
        request(Duration::from_secs(30))
    );
}

#[test]
fn c32_ready_token_and_subcommand_are_usable_as_a_line_and_an_argument() {
    assert!(!WATCHDOG_READY.contains('\n'));
    assert_eq!(WATCHDOG_SUBCOMMAND, "__model-watchdog");
    let request = request(Duration::from_secs(30));
    let args = request.to_args();
    assert!(!args.is_empty());
    assert!(args.iter().all(|arg| !arg.starts_with('-')), "{args:?}");
    assert_eq!(WatchdogRequest::from_args(&args).expect("parse"), request);
}

fn assert_invalid_config(args: &[String]) {
    match WatchdogRequest::from_args(args) {
        Err(LifecycleError::InvalidConfig(_)) => {}
        other => panic!("{args:?} gave {other:?}"),
    }
}

#[test]
fn c32_truncated_extended_and_garbage_arguments_are_invalid_config() {
    let args = request(Duration::from_secs(30)).to_args();
    for length in 0..args.len() {
        assert_invalid_config(&args[..length]);
    }
    let mut extended = args.clone();
    extended.push("surplus".to_string());
    assert_invalid_config(&extended);
    let garbage = vec!["%%garbage%%".to_string(); args.len()];
    assert_invalid_config(&garbage);
    assert_invalid_config(&[String::new()]);
}

#[test]
fn c32_relative_directories_and_malformed_durations_are_invalid_config() {
    let args = request(Duration::from_secs(30)).to_args();
    for (index, replacement) in [
        (0, "lock-dir=relative/locks"),
        (2, "heartbeat-ttl=600"),
        (2, "heartbeat-ttl=600.0"),
        (2, "heartbeat-ttl=+600.000000000"),
    ] {
        let mut changed = args.clone();
        changed[index] = replacement.to_string();
        assert_invalid_config(&changed);
    }
}

#[test]
fn c32_a_lock_directory_that_is_not_utf8_is_never_passed_to_a_process() {
    use std::os::unix::ffi::OsStringExt;
    let script = Script::new();
    let mut request = request(Duration::from_secs(30));
    request.lock_dir = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/nanna-\xff".to_vec()));
    let result = spawn_within(script.spawner(&ready_then_hold()), request);
    assert!(
        matches!(result, Err(LifecycleError::WatchdogUnavailable(_))),
        "{result:?}"
    );
    assert!(!script.dir().join("pid").exists());
}

fn nanos(max_secs: u64) -> impl Strategy<Value = Duration> {
    (0..max_secs, 0u32..1_000_000_000)
        .prop_map(|(secs, nanos)| Duration::new(secs, nanos).max(Duration::from_nanos(1)))
}

fn valid_config() -> impl Strategy<Value = LifecycleConfig> {
    (
        1u64..1_000_000,
        1u32..=1000,
        0u64..100_000,
        nanos(100_000),
        nanos(100_000),
        nanos(1000),
        nanos(1000),
    )
        .prop_map(|(ttl, share, grace, startup, lock, poll, watchdog)| {
            let heartbeat_ttl = Duration::from_secs(ttl);
            LifecycleConfig {
                heartbeat_ttl,
                heartbeat_interval: heartbeat_ttl / 4 * share / 1000,
                stop_grace: Duration::from_secs(grace),
                startup_timeout: startup,
                lock_timeout: lock,
                poll_interval: poll,
                watchdog_start_timeout: watchdog,
            }
        })
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn c32_request_arguments_round_trip_and_never_look_like_options(
        segments in prop::collection::vec("[A-Za-z0-9 _=:,'\"$;&|*?\u{e9}\u{4e16}-]{1,20}", 1..5),
        model in "[a-z0-9][a-z0-9_-]{0,20}(:[a-z0-9][a-z0-9.]{0,10})?",
        config in valid_config(),
    ) {
        let mut lock_dir = PathBuf::from("/");
        lock_dir.extend(segments);
        let request = WatchdogRequest { lock_dir, model: key(&model), config };
        let args = request.to_args();
        prop_assert!(args.iter().all(|arg| !arg.starts_with('-') && !arg.contains('\0')), "{args:?}");
        let parsed = WatchdogRequest::from_args(&args);
        prop_assert!(parsed.is_ok(), "{args:?} gave {parsed:?}");
        prop_assert_eq!(parsed.expect("checked"), request);
    }

    #[test]
    fn c32_arbitrary_arguments_are_rejected_as_invalid_config(
        args in prop::collection::vec(".{0,40}", 0..12),
    ) {
        let parsed = WatchdogRequest::from_args(&args);
        prop_assert!(matches!(parsed, Err(LifecycleError::InvalidConfig(_))), "{parsed:?}");
    }
}

struct Binary {
    temp: TempDir,
}

impl Binary {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        for dir in ["lock", "home", "bin"] {
            fs::create_dir(temp.path().join(dir)).expect("sandbox dir");
        }
        fs::set_permissions(temp.path().join("lock"), fs::Permissions::from_mode(0o700))
            .expect("lock dir mode");
        let podman = temp.path().join("bin/podman");
        let log = temp.path().join("podman.log");
        fs::write(
            &podman,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\necho fake-podman-stdout\n\
                 echo fake-podman-stderr >&2\nexit 1\n",
                log.display()
            ),
        )
        .expect("fake podman");
        fs::set_permissions(podman, fs::Permissions::from_mode(0o755)).expect("podman mode");
        Self { temp }
    }

    fn lock_dir(&self) -> PathBuf {
        self.temp.path().join("lock")
    }

    fn request(&self) -> WatchdogRequest {
        WatchdogRequest {
            lock_dir: self.lock_dir(),
            model: key(&format!("c33-binary-{}:test", std::process::id())),
            config: config(LONG_TTL),
        }
    }

    fn command(&self, args: &[String]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nanna"));
        command
            .args(args)
            .env_clear()
            .env("PATH", self.temp.path().join("bin"))
            .env("HOME", self.temp.path().join("home"))
            .env("RUST_LOG", "trace")
            .current_dir(self.temp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    fn watchdog_args(&self) -> Vec<String> {
        let mut args = vec!["__model-watchdog".to_string()];
        args.extend(self.request().to_args());
        args
    }

    fn finish(&self, args: &[String]) -> (ExitStatus, String, String) {
        let mut child = Reaped(self.command(args).spawn().expect("spawn nanna"));
        let stdout = drain(child.0.stdout.take().expect("stdout"));
        let stderr = drain(child.0.stderr.take().expect("stderr"));
        let status = child.wait();
        (
            status,
            to_eof(&stdout, "nanna stdout"),
            to_eof(&stderr, "nanna stderr"),
        )
    }

    fn start_watchdog(&self) -> (Reaped, Receiver<Vec<u8>>) {
        let mut child = Reaped(
            self.command(&self.watchdog_args())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn nanna watchdog"),
        );
        let stdout = drain(child.0.stdout.take().expect("stdout"));
        (child, stdout)
    }
}

fn assert_only_ready_line(printed: &str) {
    let lines: Vec<&str> = printed.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines, [WATCHDOG_READY], "{printed:?}");
}

#[test]
fn c33_watchdog_subcommand_prints_only_the_ready_line_and_then_detaches_stdout() {
    let binary = Binary::new();
    let (mut child, stdout) = binary.start_watchdog();
    assert_only_ready_line(&to_eof(&stdout, "watchdog stdout while it lives"));
    let pid = child.0.id();
    assert!(child.0.try_wait().expect("try wait").is_none());
    wait_until("stdout to point at null", || {
        fs::read_link(format!("/proc/{pid}/fd/1")).is_ok_and(|to| to == Path::new("/dev/null"))
    });
    let threads: Vec<String> = fs::read_dir(format!("/proc/{pid}/task"))
        .expect("watchdog threads")
        .filter_map(Result::ok)
        .filter_map(|task| fs::read_to_string(task.path().join("comm")).ok())
        .collect();
    assert!(
        threads.iter().all(|name| !name.starts_with("tokio")),
        "a tokio runtime was started: {threads:?}"
    );
    let lock = binary.lock_dir().join(format!(
        "{}.watchdog",
        binary.request().model.container_name()
    ));
    assert!(!lockable(&lock), "the watchdog lock is not held");
    let log = binary.temp.path().join("podman.log");
    let calls = || fs::read_to_string(&log).map_or(0, |text| text.lines().count());
    wait_until("the watchdog to retry after podman failures", || {
        calls() >= 3
    });
    assert!(child.0.try_wait().expect("try wait").is_none());
}

#[test]
fn c33_second_watchdog_for_a_model_exits_without_reporting_ready() {
    let binary = Binary::new();
    let (mut first, stdout) = binary.start_watchdog();
    assert_only_ready_line(&to_eof(&stdout, "first watchdog stdout"));
    let (_, out, err) = binary.finish(&binary.watchdog_args());
    assert_eq!(out, "", "{err}");
    assert!(!err.contains("panicked"), "{err}");
    assert!(first.0.try_wait().expect("try wait").is_none());
}

#[test]
fn c33_watchdog_subcommand_exits_successfully_once_the_model_is_unheld() {
    let binary = Binary::new();
    let log = binary.temp.path().join("podman.log");
    fs::write(
        binary.temp.path().join("bin/podman"),
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\ncase \"$1\" in\n\
             inspect) echo 'Error: no such container' >&2; exit 125 ;;\n\
             info) echo 'false /nonexistent/nanna-test-store' ;;\n\
             ps) echo '[]' ;;\nesac\nexit 0\n",
            log.display()
        ),
    )
    .expect("empty-store podman");
    let name = binary.request().model.container_name();
    let lease = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(binary.lock_dir().join(format!("{name}.lease")))
        .expect("lease file");
    fs4::FileExt::try_lock_shared(&lease).expect("hold a lease");
    let (mut child, stdout) = binary.start_watchdog();
    assert_only_ready_line(&to_eof(&stdout, "watchdog stdout while it lives"));
    wait_until("the watchdog to look for the container", || {
        fs::read_to_string(&log).is_ok_and(|text| text.lines().count() >= 2)
    });
    assert!(
        child.0.try_wait().expect("try wait").is_none(),
        "the watchdog left while a lease was held"
    );
    fs4::FileExt::unlock(&lease).expect("end the lease");
    let status = child.wait();
    assert!(status.success(), "{status}");
    assert!(lockable(
        &binary.lock_dir().join(format!("{name}.watchdog"))
    ));
}

#[test]
fn c33_watchdog_finishes_although_nobody_reads_its_ready_line() {
    let binary = Binary::new();
    fs::write(
        binary.temp.path().join("bin/podman"),
        "#!/bin/sh\ncase \"$1\" in\n\
         inspect) echo 'Error: no such container' >&2; exit 125 ;;\n\
         info) echo 'false /nonexistent/nanna-test-store' ;;\n\
         ps) echo '[]' ;;\nesac\nexit 0\n",
    )
    .expect("empty-store podman");
    let mut ends = [0; 2];
    assert_eq!(
        unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    let (reader, writer) = unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) };
    drop(reader);
    let mut child = Reaped(
        binary
            .command(&binary.watchdog_args())
            .stdout(Stdio::from(writer))
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nanna watchdog"),
    );
    let status = child.wait();
    assert!(status.success(), "{status}");
}

#[test]
fn c33_watchdog_main_leaves_a_watched_model_to_its_watchdog() {
    let binary = Binary::new();
    let request = binary.request();
    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(
            binary
                .lock_dir()
                .join(format!("{}.watchdog", request.model.container_name())),
        )
        .expect("watchdog lock file");
    fs4::FileExt::try_lock(&held).expect("hold the watchdog lock");
    let result = watchdog_main(&request.to_args());
    assert!(result.is_ok(), "{result:?}");
    let malformed = watchdog_main(&[]);
    assert!(
        matches!(malformed, Err(LifecycleError::InvalidConfig(_))),
        "{malformed:?}"
    );
    assert!(!binary.temp.path().join("podman.log").exists());
    let spawner = format!("{:?}", ProcessSpawner::current_exe());
    assert!(spawner.contains("/proc/self/exe"), "{spawner}");
    assert!(spawner.contains(WATCHDOG_SUBCOMMAND), "{spawner}");
}

#[test]
fn c33_subcommand_is_hidden_from_help_yet_dispatched_and_fails_cleanly() {
    let binary = Binary::new();
    for help in [["--help"], ["help"]] {
        let (status, out, err) = binary.finish(&help.map(str::to_string));
        assert!(status.success(), "{status}: {err}");
        assert!(out.contains("Usage"), "{out}");
        assert!(!out.contains("model-watchdog"), "{out}");
        assert!(!err.contains("model-watchdog"), "{err}");
    }
    let mut missing_dir = binary.request();
    missing_dir.lock_dir = binary.temp.path().join("absent");
    let mut missing = vec!["__model-watchdog".to_string()];
    missing.extend(missing_dir.to_args());
    let malformed = ["__model-watchdog", "garbage"].map(str::to_string).to_vec();
    let bare = vec!["__model-watchdog".to_string()];
    for args in [bare, malformed, missing] {
        let (status, out, err) = binary.finish(&args);
        assert!(!status.success(), "{args:?} succeeded");
        assert_eq!(out, "", "{args:?}");
        assert!(!err.contains("unrecognized subcommand"), "{err}");
        assert!(!err.contains("panicked"), "{err}");
    }
    assert!(!binary.temp.path().join("absent").exists());
}

const AGENTS: usize = 4;
const MODELS: [&str; 2] = [MODEL_A, MODEL_B];

#[derive(Debug, Clone)]
enum Step {
    Acquire { agent: usize, model: usize },
    Release { agent: usize, pick: usize },
    Drop { agent: usize, pick: usize },
    Kill { agent: usize },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (0..AGENTS, 0..MODELS.len())
            .prop_map(|(agent, model)| Step::Acquire { agent, model }),
        3 => (0..AGENTS, 0usize..8).prop_map(|(agent, pick)| Step::Release { agent, pick }),
        2 => (0..AGENTS, 0usize..8).prop_map(|(agent, pick)| Step::Drop { agent, pick }),
        2 => (0..AGENTS).prop_map(|agent| Step::Kill { agent }),
    ]
}

struct Agent {
    holder: Holder,
    pending: Option<(u32, usize)>,
    leases: BTreeMap<u32, (usize, String)>,
}

impl Agent {
    fn new(world: &World) -> Self {
        Self {
            holder: Holder::spawn(world),
            pending: None,
            leases: BTreeMap::new(),
        }
    }

    fn settle(&mut self) {
        if let Some((slot, model)) = self.pending.take() {
            let id = self.holder.acquired();
            self.leases.insert(slot, (model, id));
        }
    }

    fn pick(&self, pick: usize) -> Option<u32> {
        let slots: Vec<u32> = self.leases.keys().copied().collect();
        (!slots.is_empty()).then(|| slots[pick % slots.len()])
    }
}

fn audit(world: &World, agents: &[Agent]) {
    let containers = world.fake.containers();
    let labels: Vec<_> = containers
        .iter()
        .filter_map(|record| record.labels.get(MODEL_LABEL))
        .collect();
    let distinct: BTreeSet<_> = labels.iter().collect();
    assert_eq!(
        labels.len(),
        distinct.len(),
        "two containers per key: {containers:?}"
    );
    assert!(containers.len() <= MODELS.len(), "{containers:?}");
    for (model, id) in agents.iter().flat_map(|agent| agent.leases.values()) {
        let name = name_of(MODELS[*model]);
        assert!(
            containers
                .iter()
                .any(|record| record.name == name && &record.id == id),
            "container {id} of a live lease on {name} is gone: {:?}",
            world.fake.events()
        );
    }
}

fn assert_history_is_serial(world: &World) {
    let mut live: BTreeMap<String, String> = BTreeMap::new();
    for event in world.fake.events() {
        match event.kind {
            FakeEventKind::Ran => {
                let previous = live.insert(event.name.clone(), event.id.clone());
                assert_eq!(previous, None, "second container: {event:?}");
            }
            FakeEventKind::Removed => {
                assert_eq!(live.remove(&event.name), Some(event.id));
            }
            FakeEventKind::Beat => {
                assert_eq!(live.get(&event.name), Some(&event.id), "{event:?}");
            }
            FakeEventKind::Expired => panic!("a container expired: {event:?}"),
        }
    }
    assert!(live.is_empty(), "containers left: {live:?}");
}

fn wait_for_nothing_left(world: &World) {
    wait_until("no container, watchdog or removal record to remain", || {
        world.fake.containers().is_empty()
            && MODELS.iter().all(|model| {
                world.live_watchdogs(model).is_empty()
                    && !world.lock_file(model, "removing").exists()
            })
    });
    wait_until("every lock to be free", || {
        MODELS.iter().all(|model| {
            ["ctl", "lease", "watchdog"].iter().all(|suffix| {
                let path = world.lock_file(model, suffix);
                !path.exists() || lockable(&path)
            })
        })
    });
}

fn play(steps: &[Step], kill_at_end: &[bool]) {
    let world = World::new();
    let mut agents: Vec<Agent> = (0..AGENTS).map(|_| Agent::new(&world)).collect();
    let mut next_slot = 0;
    for step in steps {
        audit(&world, &agents);
        match *step {
            Step::Acquire { agent, model } => {
                let agent = &mut agents[agent];
                agent.settle();
                next_slot += 1;
                agent
                    .holder
                    .send(&format!("acquire {next_slot} {}", MODELS[model]));
                agent.pending = Some((next_slot, model));
            }
            Step::Release { agent, pick } | Step::Drop { agent, pick } => {
                agents[agent].settle();
                audit(&world, &agents);
                let agent = &mut agents[agent];
                let Some(slot) = agent.pick(pick) else {
                    continue;
                };
                let id = agent.leases[&slot].1.clone();
                agent.holder.assert_holds(slot, &id);
                agent.leases.remove(&slot);
                if matches!(step, Step::Release { .. }) {
                    let released = agent.holder.release(slot);
                    assert!(
                        ["Stopped", "StillHeld", "AlreadyAbsent"].contains(&released.as_str()),
                        "{released}"
                    );
                } else {
                    agent.holder.drop_lease(slot);
                }
            }
            Step::Kill { agent } => {
                agents[agent].holder.kill();
                agents[agent] = Agent::new(&world);
            }
        }
    }
    for index in 0..agents.len() {
        agents[index].settle();
        audit(&world, &agents);
        let kill = kill_at_end[index];
        let agent = &mut agents[index];
        let slots: Vec<u32> = agent.leases.keys().copied().collect();
        if kill {
            agent.leases.clear();
            agent.holder.kill();
        } else {
            for slot in slots {
                let (_, id) = agent.leases.remove(&slot).expect("listed slot");
                agent.holder.assert_holds(slot, &id);
                let released = agent.holder.release(slot);
                assert!(
                    ["Stopped", "StillHeld", "AlreadyAbsent"].contains(&released.as_str()),
                    "{released}"
                );
            }
        }
    }
    wait_for_nothing_left(&world);
    assert_history_is_serial(&world);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 5,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn c34_randomized_multiprocess_runs_keep_the_container_invariants(
        steps in prop::collection::vec(step(), 20..45),
        kill_at_end in prop::collection::vec(any::<bool>(), AGENTS),
    ) {
        play(&steps, &kill_at_end);
    }
}

#[test]
fn c34_scripted_overlapping_acquires_kills_and_releases_end_with_none() {
    let mut steps = Vec::new();
    for round in 0..3 {
        for agent in 0..AGENTS {
            steps.push(Step::Acquire {
                agent,
                model: (agent + round) % MODELS.len(),
            });
        }
        steps.push(Step::Kill { agent: round });
        steps.push(Step::Release {
            agent: (round + 1) % AGENTS,
            pick: round,
        });
        steps.push(Step::Drop {
            agent: (round + 2) % AGENTS,
            pick: 0,
        });
        steps.push(Step::Acquire {
            agent: round,
            model: 0,
        });
        steps.push(Step::Kill { agent: round });
    }
    play(&steps, &[true, false, true, false]);
}

#[test]
fn c34_kills_during_a_burst_of_acquires_never_disturb_the_survivors() {
    let world = World::new();
    for _ in 0..3 {
        let mut holders: Vec<Holder> = (0..5).map(|_| Holder::spawn(&world)).collect();
        holders.iter_mut().for_each(Holder::ping);
        world.fake.pause(FakeOp::Probe);
        for holder in &mut holders {
            holder.send(&format!("acquire 0 {MODEL_A}"));
        }
        wait_until("one acquire to reach the probe", || {
            holders.iter_mut().for_each(Holder::assert_silent);
            let waiting = world.fake.waiting(FakeOp::Probe);
            holders.iter().any(|holder| waiting.contains(&holder.pid()))
        });
        let waiting = world.fake.waiting(FakeOp::Probe);
        let owner = holders
            .iter()
            .position(|holder| waiting.contains(&holder.pid()))
            .expect("an acquire is in the probe");
        let mut doomed = vec![holders.remove(owner), holders.remove(0)];
        let mut survivors = holders;
        for holder in &mut doomed {
            holder.kill();
        }
        world.fake.resume(FakeOp::Probe);
        let ids: Vec<String> = survivors.iter_mut().map(Holder::acquired).collect();
        assert!(ids.iter().all(|id| id == &ids[0]), "{ids:?}");
        world.assert_single_container(MODEL_A, &ids[0]);
        for holder in &mut survivors {
            holder.assert_holds(0, &ids[0]);
        }
        let last = survivors.len() - 1;
        for (index, holder) in survivors.iter_mut().enumerate() {
            holder.assert_holds(0, &ids[0]);
            if index == last {
                holder.release_last(0);
            } else {
                assert_eq!(holder.release(0), "StillHeld");
            }
        }
        assert!(world.fake.containers().is_empty());
    }
    wait_until("watchdogs to finish", || {
        world.live_watchdogs(MODEL_A).is_empty()
    });
    assert_history_is_serial(&world);
}

fn processes_mentioning(needle: &str) -> Vec<u32> {
    fs::read_dir("/proc")
        .expect("process table")
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|line| String::from_utf8_lossy(&line).contains(needle))
        })
        .collect()
}

struct Detached(String);

impl Drop for Detached {
    fn drop(&mut self) {
        for pid in processes_mentioning(&self.0) {
            if let Ok(pid) = i32::try_from(pid) {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

#[test]
fn c32_spawned_nanna_watchdog_leads_its_own_session_without_inherited_descriptors() {
    let binary = Binary::new();
    let lock_dir = binary.lock_dir().display().to_string();
    let _cleanup = Detached(lock_dir.clone());
    let spawner = ProcessSpawner::new(
        which::which("env").expect("env is installed"),
        vec![
            format!("PATH={}", binary.temp.path().join("bin").display()),
            env!("CARGO_BIN_EXE_nanna").to_string(),
            "__model-watchdog".to_string(),
        ],
    );
    let null = File::open("/dev/null").expect("open /dev/null");
    let inherited = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 700) };
    assert!(inherited >= 700, "{}", std::io::Error::last_os_error());
    let spawned = spawn_within(spawner, binary.request());
    unsafe {
        libc::close(inherited);
    }
    spawned.expect("spawn succeeds");

    let pids = processes_mentioning(&lock_dir);
    assert_eq!(pids.len(), 1, "{pids:?}");
    let pid = pids[0];
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).expect("stat");
    let fields: Vec<&str> = stat[stat.rfind(')').expect("stat") + 1..]
        .split_whitespace()
        .collect();
    assert_eq!(fields[3], pid.to_string(), "not a session leader: {stat}");
    assert!(
        !Path::new(&format!("/proc/{pid}/fd/{inherited}")).exists(),
        "descriptor {inherited} reached the watchdog"
    );
}
