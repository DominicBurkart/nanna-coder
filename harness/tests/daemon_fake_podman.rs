#![cfg(unix)]

use harness::daemon::config::Timeouts;
use harness::daemon::ensure::{ensure, wait_ready, Ensured, Env, Systemd};
use harness::daemon::error::DaemonError;
use harness::daemon::manage;
use harness::daemon::podman::ContainerState;
use harness::daemon::proxy::{run_proxy, PodmanConnector, ProxyOptions};
use harness::daemon::{DaemonConfig, Podman};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const FAKE_BODY: &str = include_str!("fixtures/fake_podman.sh");

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    command.args(args).current_dir(dir);
    for (key, _) in std::env::vars() {
        if key.starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let status = command
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn find_in_path(program: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from(format!("/bin/{program}")))
}

fn ollama_is_listening() -> bool {
    std::net::TcpStream::connect_timeout(
        &"127.0.0.1:11434".parse().unwrap(),
        Duration::from_millis(200),
    )
    .is_ok()
}

struct Fake {
    dir: tempfile::TempDir,
    env: Env,
}

impl Fake {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("nd")
            .tempdir_in("/tmp")
            .unwrap();
        let root = dir.path();
        let script = root.join("podman");
        let header = format!(
            "#!{}\nexport FAKE_PODMAN_DIR='{}'\nexport NANNA_BIN='{}'\n",
            find_in_path("bash").display(),
            root.join("fake").display(),
            env!("CARGO_BIN_EXE_nanna")
        );
        std::fs::write(&script, format!("{header}{FAKE_BODY}")).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let volumes = root.join("fake/volumes");
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/identities/global");
        copy_dir(&fixtures, &volumes.join("t-config/agents"));
        std::fs::create_dir_all(root.join("fake/pods")).unwrap();
        std::fs::write(root.join("fake/pods/t-pod"), "").unwrap();
        let mut config = DaemonConfig::from_lookup(&|_| None);
        config.name = "t-daemon".into();
        config.image = "img:test".into();
        config.pod = Some("t-pod".into());
        config.model = "qwen3:0.6b".into();
        config.state_volume = "t-state".into();
        config.config_volume = "t-config".into();
        config.cargo_volume = "t-cargo".into();
        config.repo_prefix = "t-repo-".into();
        config
            .extra_env
            .push(("NANNA_AUDIT_TIMEOUT_SECS".into(), "2".into()));
        let env = Env {
            podman: Podman::with_program(&script),
            systemd: Systemd::new("/nonexistent/systemctl", root.join("units")),
            config,
            timeouts: Timeouts {
                start: Duration::from_secs(20),
                ready: Duration::from_secs(40),
                poll: Duration::from_millis(100),
            },
        };
        Self { dir, env }
    }

    fn fake_dir(&self) -> PathBuf {
        self.dir.path().join("fake")
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.fake_dir().join("calls.log")).unwrap_or_default()
    }

    fn container_dir(&self) -> PathBuf {
        self.fake_dir().join("containers/t-daemon")
    }

    fn pid(&self) -> i32 {
        std::fs::read_to_string(self.container_dir().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn crash(&self) {
        let pid = self.pid();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && process_runs(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn add_repo(&self, name: &str) {
        let repo = self
            .fake_dir()
            .join("volumes")
            .join(format!("t-repo-{name}"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &["remote", "add", "origin", "https://github.com/example/repo"],
        );
        std::fs::write(repo.join("README"), "x").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
    }

    fn set_labels(&self, json: &str) {
        std::fs::write(self.container_dir().join("labels.json"), json).unwrap();
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.container_dir().join("pid")) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

fn process_runs(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => true,
    }
}

fn guard() -> bool {
    if ollama_is_listening() {
        eprintln!("skipping: a model server is listening on 11434 and the test daemon would reach it; run with the connect guard");
        return false;
    }
    true
}

#[tokio::test]
async fn a_missing_daemon_is_created_with_the_security_invariants_then_reused() {
    if !guard() {
        return;
    }
    let fake = Fake::new();
    assert_eq!(ensure(&fake.env).await.unwrap(), Ensured::Created);
    assert_eq!(ensure(&fake.env).await.unwrap(), Ensured::AlreadyRunning);
    let calls = fake.calls();
    let runs: Vec<&str> = calls.lines().filter(|l| l.starts_with("run ")).collect();
    assert_eq!(runs.len(), 1, "{calls}");
    let run = runs[0];
    assert!(run.contains("--label io.nanna.wire=1"), "{run}");
    assert!(run.contains("--restart=on-failure:5"), "{run}");
    assert!(run.contains("-v t-state:/state"), "{run}");
    for forbidden in [
        "--privileged",
        "--security-opt",
        " -p ",
        "--publish",
        ":z",
        ":Z",
        "--cap-add",
    ] {
        assert!(!run.contains(forbidden), "{forbidden} in {run}");
    }
}

#[tokio::test]
async fn a_stopped_container_is_started_and_a_crashed_one_is_restarted() {
    if !guard() {
        return;
    }
    let fake = Fake::new();
    ensure(&fake.env).await.unwrap();
    fake.crash();
    assert_eq!(
        fake.env.podman.container_state("t-daemon").await.unwrap(),
        ContainerState::Stopped
    );
    assert_eq!(ensure(&fake.env).await.unwrap(), Ensured::Started);
    assert_eq!(ensure(&fake.env).await.unwrap(), Ensured::AlreadyRunning);
    assert!(
        fake.calls()
            .lines()
            .filter(|l| l.starts_with("run "))
            .count()
            == 1
    );
}

#[tokio::test]
async fn a_wire_mismatch_is_refused_and_the_running_daemon_is_left_alone() {
    if !guard() {
        return;
    }
    let fake = Fake::new();
    ensure(&fake.env).await.unwrap();
    fake.set_labels(r#"{"io.nanna.version":"9.9.9","io.nanna.wire":"2"}"#);
    let error = ensure(&fake.env).await.unwrap_err();
    assert!(matches!(error, DaemonError::VersionMismatch(_)), "{error}");
    assert!(error.to_string().contains("nanna daemon restart"));
    assert_eq!(
        fake.env.podman.container_state("t-daemon").await.unwrap(),
        ContainerState::Running
    );
    fake.set_labels("{}");
    assert!(matches!(
        ensure(&fake.env).await,
        Err(DaemonError::VersionMismatch(_))
    ));
}

#[tokio::test]
async fn a_missing_catalog_or_pod_fails_closed_without_creating_anything() {
    let mut fake = Fake::new();
    std::fs::remove_dir_all(fake.fake_dir().join("volumes/t-config")).unwrap();
    let error = ensure(&fake.env).await.unwrap_err();
    assert!(
        matches!(error, DaemonError::MissingVolume { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("nanna daemon catalog install"));
    std::fs::create_dir_all(fake.fake_dir().join("volumes/t-config")).unwrap();
    fake.env.config.pod = Some("absent-pod".into());
    assert!(matches!(
        ensure(&fake.env).await,
        Err(DaemonError::MissingPod { .. })
    ));
    assert!(!fake.calls().lines().any(|l| l.starts_with("run ")));
}

#[tokio::test]
async fn a_missing_runtime_is_reported_by_name() {
    let mut fake = Fake::new();
    fake.env.podman = Podman::with_program("/nonexistent/podman");
    let error = ensure(&fake.env).await.unwrap_err();
    assert!(matches!(error, DaemonError::RuntimeMissing(_)));
    assert!(error.is_fatal());
}

#[tokio::test]
async fn losing_the_create_race_attaches_to_the_winner() {
    if !guard() {
        return;
    }
    let fake = Fake::new();
    std::fs::write(fake.fake_dir().join("race-once"), "").unwrap();
    assert_eq!(ensure(&fake.env).await.unwrap(), Ensured::Created);
    assert_eq!(
        fake.env.podman.container_state("t-daemon").await.unwrap(),
        ContainerState::Running
    );
}

#[tokio::test]
async fn a_failing_create_is_a_retryable_runtime_error() {
    let fake = Fake::new();
    std::fs::write(fake.fake_dir().join("fail-run"), "").unwrap();
    let error = ensure(&fake.env).await.unwrap_err();
    assert!(matches!(error, DaemonError::Runtime { .. }), "{error}");
    assert!(!error.is_fatal());
}

#[tokio::test]
async fn a_daemon_that_never_opens_its_socket_times_out_with_its_logs() {
    let mut fake = Fake::new();
    std::fs::create_dir_all(fake.fake_dir()).unwrap();
    std::fs::write(fake.fake_dir().join("mode"), "hang").unwrap();
    fake.env.timeouts.ready = Duration::from_secs(1);
    let error = ensure(&fake.env).await.unwrap_err();
    assert!(matches!(error, DaemonError::NotReady { .. }), "{error}");
}

#[tokio::test]
async fn a_daemon_that_exits_while_starting_reports_it() {
    let fake = Fake::new();
    std::fs::create_dir_all(fake.fake_dir()).unwrap();
    std::fs::write(fake.fake_dir().join("mode"), "exit").unwrap();
    let error = ensure(&fake.env).await.unwrap_err();
    assert!(matches!(error, DaemonError::Exited { .. }), "{error}");
}

#[tokio::test]
async fn stop_removes_the_container_but_keeps_the_volumes() {
    if !guard() {
        return;
    }
    let fake = Fake::new();
    ensure(&fake.env).await.unwrap();
    let (report, running) = manage::status(&fake.env).await.unwrap();
    assert!(running, "{report}");
    assert!(report.contains("version: matches this client"), "{report}");
    assert!(report.contains("tasks: none"), "{report}");
    assert!(manage::stop(&fake.env).await.unwrap());
    assert!(!manage::stop(&fake.env).await.unwrap());
    assert!(fake.fake_dir().join("volumes/t-state").is_dir());
    let (report, running) = manage::status(&fake.env).await.unwrap();
    assert!(!running && report.contains("absent"), "{report}");
}

struct Session {
    input: Option<tokio::io::DuplexStream>,
    lines: tokio::sync::mpsc::UnboundedReceiver<Value>,
    done: tokio::task::JoinHandle<Result<(), harness::daemon::proxy::ProxyError>>,
    next_id: u64,
}

fn connect(env: &Env) -> Session {
    let (input, proxy_in) = tokio::io::duplex(1 << 16);
    let (proxy_out, reader) = tokio::io::duplex(1 << 16);
    let (tx, lines) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(value);
            }
        }
    });
    let connector = Arc::new(PodmanConnector {
        env: env.clone(),
        client: "conformance".into(),
    });
    let options = ProxyOptions {
        backoff_min: Duration::from_millis(100),
        backoff_max: Duration::from_millis(500),
        queue_window: Duration::from_secs(60),
        ..ProxyOptions::default()
    };
    let done = tokio::spawn(run_proxy(connector, options, proxy_in, proxy_out));
    Session {
        input: Some(input),
        lines,
        done,
        next_id: 1,
    }
}

impl Session {
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut bytes = serde_json::to_vec(&request).unwrap();
        bytes.push(b'\n');
        self.input
            .as_mut()
            .unwrap()
            .write_all(&bytes)
            .await
            .unwrap();
        loop {
            let value = tokio::time::timeout(Duration::from_secs(90), self.lines.recv())
                .await
                .expect("no reply")
                .expect("session closed");
            if value["id"] == id {
                return value;
            }
        }
    }

    async fn notify(&mut self, method: &str) {
        let line = format!("{}\n", json!({"jsonrpc":"2.0","method":method}));
        self.input
            .as_mut()
            .unwrap()
            .write_all(line.as_bytes())
            .await
            .unwrap();
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self
            .call("tools/call", json!({"name":name,"arguments":arguments}))
            .await;
        if reply.get("error").is_some() {
            return reply;
        }
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("{}");
        serde_json::from_str(text).unwrap_or(reply)
    }

    async fn tool_retrying(&mut self, name: &str, arguments: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let reply = self.tool(name, arguments.clone()).await;
            let lost = reply["error"]["code"] == -32000;
            if !lost || Instant::now() > deadline {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    async fn initialize(&mut self) {
        let reply = self
            .call(
                "initialize",
                json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"conformance","version":"0"}}),
            )
            .await;
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25", "{reply}");
        self.notify("notifications/initialized").await;
    }

    async fn close(mut self) {
        self.input = None;
        let finished = tokio::time::timeout(Duration::from_secs(20), self.done).await;
        assert!(matches!(finished, Ok(Ok(Ok(())))), "{finished:?}");
    }
}

async fn wait_terminal(session: &mut Session, task_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let status = session
            .tool_retrying("get_task_status", json!({"task_id": task_id}))
            .await;
        let text = status["status"].as_str().unwrap_or("");
        if matches!(text, "completed" | "failed" | "cancelled") {
            return status;
        }
        assert!(Instant::now() < deadline, "task never finished: {status}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_session_survives_a_daemon_crash_and_results_outlive_both() {
    if !guard() {
        return;
    }
    let fake = Fake::new();
    fake.add_repo("demo");
    let mut session = connect(&fake.env);
    session.initialize().await;
    let tools = session.call("tools/list", json!({})).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"assign_task") && names.contains(&"get_task_result"));

    let args = json!({"description":"say hello","repo_path":"demo","identity":"rust-implementer","client_ref":"conf-1"});
    let created = session.tool("assign_task", args.clone()).await;
    let task_id = created["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"))
        .to_string();
    let terminal = wait_terminal(&mut session, &task_id).await;
    assert_eq!(terminal["status"], "failed", "{terminal}");

    fake.crash();
    let after_crash = session
        .tool_retrying("get_task_result", json!({"task_id": task_id}))
        .await;
    assert!(after_crash.get("error").is_none(), "{after_crash}");
    assert_eq!(after_crash["status"], "failed", "{after_crash}");

    let repeated = session.tool_retrying("assign_task", args).await;
    assert_eq!(
        repeated["task_id"],
        task_id.as_str(),
        "client_ref must survive the restart: {repeated}"
    );
    session.close().await;

    let mut second = connect(&fake.env);
    second.initialize().await;
    let listed = second.tool("list_tasks", json!({})).await;
    assert!(listed.to_string().contains(&task_id), "{listed}");
    let result = second
        .tool("get_task_result", json!({"task_id": task_id}))
        .await;
    assert_eq!(result["status"], "failed", "{result}");
    second.close().await;
    assert_eq!(
        fake.env.podman.container_state("t-daemon").await.unwrap(),
        ContainerState::Running,
        "a client leaving must not stop the daemon"
    );
    let _ = wait_ready(&fake.env).await;
}

#[tokio::test]
async fn restart_replaces_the_container_and_refuses_nothing_when_idle() {
    if !guard() {
        return;
    }
    let fake = Fake::new();
    ensure(&fake.env).await.unwrap();
    let before = fake.pid();
    manage::restart(&fake.env, false).await.unwrap();
    assert_ne!(before, fake.pid());
    assert_eq!(
        fake.env.podman.container_state("t-daemon").await.unwrap(),
        ContainerState::Running
    );
}
