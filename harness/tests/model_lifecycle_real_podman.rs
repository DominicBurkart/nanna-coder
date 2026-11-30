#![cfg(unix)]

#[path = "model_lifecycle_support/podman.rs"]
mod podman;

use harness::model_lifecycle::{
    ContainerState, HealthProbe, Heartbeat, Launch, LifecycleConfig, LockDomain, ModelKey,
    ModelLeaser, ModelRuntime, ModelSpec, MonotonicTimer, PodmanRuntime, ProcessSpawner, Readiness,
    Released, RuntimeError, DOMAIN_LABEL, WATCHDOG_SUBCOMMAND,
};
use podman::*;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const REAL_FLAG: &str = "NANNA_REAL_PODMAN";
const HOLDER_DIR: &str = "NANNA_C40_HOLDER_DIR";
const HOLDER_MODEL: &str = "NANNA_C40_HOLDER_MODEL";
const WATCHDOG_MARK: &str = "NANNA_C40_MARK";
const ALPINE: &str = "docker.io/library/alpine:latest";
const REAL_TTL: Duration = Duration::from_secs(20);
const REAL_LIMIT: Duration = Duration::from_secs(240);

fn real_podman_requested() -> bool {
    std::env::var(REAL_FLAG).as_deref() == Ok("1")
}

fn bounded_status(program: &str, args: &[&str]) -> (bool, String) {
    let scratch = tempfile::tempdir().unwrap();
    let out = scratch.path().join("out");
    let sink = fs::File::create(&out).unwrap();
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(sink.try_clone().unwrap())
        .stderr(sink)
        .spawn();
    let Ok(child) = child else {
        return (false, format!("{program} did not start"));
    };
    let status = Reaped(child).finish(Duration::from_secs(60));
    (
        status.is_some_and(|status| status.success()),
        fs::read_to_string(&out).unwrap_or_default(),
    )
}

fn require_alpine() {
    let (present, output) = bounded_status("podman", &["image", "exists", ALPINE]);
    assert!(present, "{ALPINE} must be present locally: {output}");
}

fn unique() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

struct Cleanup {
    domain: Option<String>,
    names: Arc<Mutex<Vec<String>>>,
    unit: Option<String>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(unit) = &self.unit {
            bounded_status("systemctl", &["--user", "stop", unit]);
        }
        if let Some(domain) = &self.domain {
            kill_marked(&format!("{WATCHDOG_MARK}={domain}"));
            let filter = format!("label={DOMAIN_LABEL}={domain}");
            let (listed, ids) =
                bounded_status("podman", &["ps", "--all", "--quiet", "--filter", &filter]);
            if listed {
                for id in ids.split_whitespace() {
                    bounded_status("podman", &["rm", "--force", "--ignore", "--time", "1", id]);
                }
            }
        }
        let names = self
            .names
            .lock()
            .map(|names| names.clone())
            .unwrap_or_default();
        for name in &names {
            bounded_status(
                "podman",
                &["rm", "--force", "--ignore", "--time", "1", name],
            );
        }
    }
}

fn kill_marked(mark: &str) {
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    for entry in entries {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        if pid <= 1 || pid == std::process::id() as i32 {
            continue;
        }
        let environ = fs::read(entry.path().join("environ")).unwrap_or_default();
        if environ
            .split(|byte| *byte == 0)
            .any(|variable| variable == mark.as_bytes())
        {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

struct ListeningProbe;

impl HealthProbe for ListeningProbe {
    fn probe(&self, _endpoint: SocketAddr, _model: &ModelKey) -> Readiness {
        Readiness::Ready
    }
}

fn real_config() -> LifecycleConfig {
    LifecycleConfig {
        heartbeat_ttl: REAL_TTL,
        heartbeat_interval: Duration::from_secs(2),
        stop_grace: Duration::from_secs(1),
        startup_timeout: Duration::from_secs(90),
        lock_timeout: Duration::from_secs(90),
        poll_interval: Duration::from_millis(500),
        watchdog_start_timeout: Duration::from_secs(30),
    }
}

fn real_spec(model: &str) -> ModelSpec {
    ModelSpec {
        model: ModelKey::parse(model).expect("valid model"),
        image: ALPINE.to_string(),
        command: vec!["sleep".to_string(), "600".to_string()],
        port: 8080,
        env: BTreeMap::new(),
        volumes: Vec::new(),
        devices: Vec::new(),
    }
}

fn real_leaser(dir: &Path) -> ModelLeaser {
    let domain = LockDomain::open(dir).expect("temporary lock root opens");
    let mark = format!("{WATCHDOG_MARK}={}", dir.display());
    let spawner = ProcessSpawner::new(
        which::which("env").expect("env is installed"),
        vec![
            mark,
            env!("CARGO_BIN_EXE_nanna").to_string(),
            WATCHDOG_SUBCOMMAND.to_string(),
        ],
    );
    ModelLeaser::new(
        domain,
        real_config(),
        Arc::new(PodmanRuntime::system()),
        Arc::new(ListeningProbe),
        Arc::new(spawner),
        Arc::new(MonotonicTimer::new()),
    )
    .expect("leaser builds")
}

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn container_exists(name: &str) -> bool {
    bounded_status("podman", &["container", "exists", name]).0
}

fn removed_within(name: &str, limit: Duration) -> bool {
    eventually(limit, || !container_exists(name))
}

#[test]
fn c40_real_podman_acquire_share_release() {
    if !real_podman_requested() {
        return;
    }
    let dir = private_dir();
    let names = Arc::new(Mutex::new(Vec::new()));
    let _cleanup = Cleanup {
        domain: Some(dir.path().display().to_string()),
        names: names.clone(),
        unit: None,
    };
    let root = dir.path().to_path_buf();
    within_limit(REAL_LIMIT, move || {
        require_alpine();
        let spec = real_spec(&format!("nanna-test/c40-share-{}", unique()));
        let name = spec.model.container_name();
        names.lock().unwrap().push(name.clone());
        let leaser = real_leaser(&root);

        let first = leaser.acquire(&spec).expect("first acquire");
        let second = leaser.acquire(&spec).expect("second acquire");
        assert_eq!(first.container_id(), second.container_id());
        assert_eq!(first.endpoint(), second.endpoint());
        assert!(first.endpoint().ip().is_loopback());
        assert_ne!(first.endpoint().port(), 11434);
        assert_eq!(first.base_url(), format!("http://{}", first.endpoint()));

        let record = PodmanRuntime::system()
            .inspect(&name)
            .expect("inspect")
            .expect("container exists");
        assert_eq!(record.id, first.container_id());
        assert_eq!(record.state, ContainerState::Running);
        assert_eq!(record.endpoint, Some(first.endpoint()));
        assert_eq!(
            record.labels.get(DOMAIN_LABEL),
            Some(&root.display().to_string())
        );
        let listed = PodmanRuntime::system()
            .list(&root.display().to_string())
            .expect("list");
        assert_eq!(listed, vec![name.clone()]);

        thread::sleep(REAL_TTL + Duration::from_secs(5));
        assert!(!first.is_lost() && !second.is_lost());
        assert!(container_exists(&name), "expired while held");

        assert_eq!(first.release().expect("release"), Released::StillHeld);
        assert!(container_exists(&name));
        assert_eq!(second.release().expect("release"), Released::Stopped);
        assert!(!container_exists(&name), "B1");

        let dropped = leaser.acquire(&spec).expect("acquire again");
        discard(dropped);
        let fast = REAL_TTL - real_config().heartbeat_interval;
        assert!(removed_within(&name, fast), "B2");
    });
}

#[test]
fn c40_real_podman_deadman_expiry() {
    if !real_podman_requested() {
        return;
    }
    let name = format!("nanna-lc-test-deadman-{}", unique());
    let _cleanup = Cleanup {
        domain: None,
        names: Arc::new(Mutex::new(vec![name.clone()])),
        unit: None,
    };
    within_limit(REAL_LIMIT, move || {
        require_alpine();
        let runtime = PodmanRuntime::system();
        assert_eq!(runtime.inspect(&name).expect("inspect absent"), None);
        let launch = Launch {
            name: name.clone(),
            image: ALPINE.to_string(),
            labels: map(&[("nanna.test.c40", &name)]),
            port: 8080,
            env: BTreeMap::new(),
            volumes: Vec::new(),
            devices: Vec::new(),
            command: strings(&["sleep", "600"]),
            heartbeat_ttl: REAL_TTL,
            stop_grace: Duration::from_secs(1),
        };
        runtime.run(&launch).expect("run");
        assert!(matches!(
            runtime.run(&launch),
            Err(RuntimeError::NameInUse(_))
        ));
        let record = runtime.inspect(&name).expect("inspect").expect("present");
        assert_eq!(record.state, ContainerState::Running);
        assert!(record.endpoint.is_some_and(|e| e.port() != 11434));
        let start = Instant::now();
        while start.elapsed() < REAL_TTL * 2 {
            assert_eq!(
                runtime.heartbeat(&record.id).expect("heartbeat"),
                Heartbeat::Alive
            );
            thread::sleep(Duration::from_secs(1));
        }
        assert!(
            removed_within(&name, REAL_TTL + PATIENCE),
            "dead-man switch did not stop the container"
        );
        assert_eq!(
            runtime.heartbeat(&record.id).expect("heartbeat"),
            Heartbeat::Gone
        );
        runtime
            .remove(&record.id, Duration::from_secs(1))
            .expect("removing an absent container succeeds");
    });
}

fn hold_inside_unit(dir: &str, model: &str) {
    let dir = PathBuf::from(dir);
    let leaser = real_leaser(&dir);
    let spec = if std::env::var_os(HOLDER_LISTENS).is_some() {
        listening_spec(model)
    } else {
        real_spec(model)
    };
    let lease = leaser.acquire(&spec).expect("holder acquire");
    let staged = dir.join("holder.tmp");
    fs::write(&staged, lease.container_id()).unwrap();
    fs::rename(staged, dir.join("holder.ready")).unwrap();
    thread::sleep(REAL_LIMIT);
    discard(lease);
}

const HOLDER_LISTENS: &str = "NANNA_C40_HOLDER_LISTENS";

fn listening_spec(model: &str) -> ModelSpec {
    let serve =
        "while :; do printf 'HTTP/1.0 200 OK\\r\\n\\r\\nok' | nc -l -p 8080 >/dev/null; done";
    ModelSpec {
        command: vec!["sh".to_string(), "-c".to_string(), serve.to_string()],
        ..real_spec(model)
    }
}

fn answers(endpoint: SocketAddr) -> bool {
    eventually(Duration::from_secs(20), || {
        let Ok(mut stream) = TcpStream::connect_timeout(&endpoint, Duration::from_secs(2)) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut body = String::new();
        let _ = stream.read_to_string(&mut body);
        body.ends_with("ok")
    })
}

#[test]
fn c40_real_podman_endpoint_survives_the_creators_stopped_unit() {
    if !real_podman_requested() {
        return;
    }
    if let (Ok(dir), Ok(model)) = (std::env::var(HOLDER_DIR), std::env::var(HOLDER_MODEL)) {
        hold_inside_unit(&dir, &model);
        return;
    }
    let dir = private_dir();
    let token = unique();
    let unit = format!("nanna-c40-creator-{token}.service");
    let names = Arc::new(Mutex::new(Vec::new()));
    let _cleanup = Cleanup {
        domain: Some(dir.path().display().to_string()),
        names: names.clone(),
        unit: Some(unit.clone()),
    };
    let root = dir.path().to_path_buf();
    within_limit(REAL_LIMIT, move || {
        require_alpine();
        let model = format!("nanna-test/c40-creator-{token}");
        let spec = listening_spec(&model);
        names.lock().unwrap().push(spec.model.container_name());
        let leaser = real_leaser(&root);

        let exe = std::env::current_exe().unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let settings = [
            format!("--unit={unit}"),
            format!("--setenv={REAL_FLAG}=1"),
            format!("--setenv={HOLDER_DIR}={}", root.display()),
            format!("--setenv={HOLDER_MODEL}={model}"),
            format!("--setenv={HOLDER_LISTENS}=1"),
            format!("--setenv=PATH={path}"),
            format!("--property=RuntimeMaxSec={}", REAL_LIMIT.as_secs()),
        ];
        let mut args: Vec<&str> = vec!["--user", "--collect", "--quiet"];
        args.extend(settings.iter().map(String::as_str));
        args.extend([
            exe.to_str().unwrap(),
            "c40_real_podman_endpoint_survives_the_creators_stopped_unit",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ]);
        let (started, output) = bounded_status("systemd-run", &args);
        assert!(started, "systemd-run failed: {output}");
        let ready = root.join("holder.ready");
        assert!(
            eventually(Duration::from_secs(90), || ready.exists()),
            "creator unit never acquired"
        );
        let shared = leaser.acquire(&spec).expect("share with the creator");
        assert!(answers(shared.endpoint()), "unreachable before the stop");

        let (stopped, output) = bounded_status("systemctl", &["--user", "stop", &unit]);
        assert!(stopped, "systemctl stop failed: {output}");
        thread::sleep(Duration::from_secs(2));
        assert!(
            answers(shared.endpoint()),
            "endpoint died with the creator's unit"
        );
        assert_eq!(shared.release().expect("release"), Released::Stopped);
    });
}

#[test]
fn c40_real_podman_holder_in_a_stopped_systemd_unit() {
    if !real_podman_requested() {
        return;
    }
    if let (Ok(dir), Ok(model)) = (std::env::var(HOLDER_DIR), std::env::var(HOLDER_MODEL)) {
        hold_inside_unit(&dir, &model);
        return;
    }
    let dir = private_dir();
    let token = unique();
    let unit = format!("nanna-c40-holder-{token}.service");
    let names = Arc::new(Mutex::new(Vec::new()));
    let _cleanup = Cleanup {
        domain: Some(dir.path().display().to_string()),
        names: names.clone(),
        unit: Some(unit.clone()),
    };
    let root = dir.path().to_path_buf();
    within_limit(REAL_LIMIT, move || {
        require_alpine();
        let model = format!("nanna-test/c40-unit-{token}");
        let spec = real_spec(&model);
        let name = spec.model.container_name();
        names.lock().unwrap().push(name.clone());
        let leaser = real_leaser(&root);

        let exe = std::env::current_exe().unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let settings = [
            format!("--unit={unit}"),
            format!("--setenv={REAL_FLAG}=1"),
            format!("--setenv={HOLDER_DIR}={}", root.display()),
            format!("--setenv={HOLDER_MODEL}={model}"),
            format!("--setenv=PATH={path}"),
            format!("--property=RuntimeMaxSec={}", REAL_LIMIT.as_secs()),
        ];
        let mut args: Vec<&str> = vec!["--user", "--collect", "--quiet"];
        args.extend(settings.iter().map(String::as_str));
        args.extend([
            exe.to_str().unwrap(),
            "c40_real_podman_holder_in_a_stopped_systemd_unit",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ]);
        let (started, output) = bounded_status("systemd-run", &args);
        assert!(started, "systemd-run failed: {output}");

        let ready = root.join("holder.ready");
        assert!(
            eventually(Duration::from_secs(90), || ready.exists()),
            "holder unit never acquired: {}",
            bounded_status(
                "journalctl",
                &["--user", "--unit", &unit, "--no-pager", "--lines", "50"]
            )
            .1
        );
        let held = fs::read_to_string(&ready).unwrap();
        let shared = leaser.acquire(&spec).expect("share with the unit holder");
        assert_eq!(shared.container_id(), held);
        assert_eq!(shared.release().expect("release"), Released::StillHeld);
        thread::sleep(REAL_TTL + Duration::from_secs(5));
        assert!(container_exists(&name), "expired while the unit held it");

        let (stopped, output) = bounded_status("systemctl", &["--user", "stop", &unit]);
        assert!(stopped, "systemctl stop failed: {output}");
        assert!(
            removed_within(&name, REAL_TTL + PATIENCE),
            "container outlived its stopped holder"
        );
    });
}
