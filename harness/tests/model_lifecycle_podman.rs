#![cfg(unix)]

use harness::model_lifecycle::{
    deadman_script, heartbeat_script, ContainerRecord, ContainerState, DeadlineRunner, HealthProbe,
    Heartbeat, Launch, LifecycleConfig, LockDomain, ModelKey, ModelLeaser, ModelRuntime, ModelSpec,
    MonotonicTimer, NamedVolume, OllamaProbe, PodmanRuntime, ProcessSpawner, Readiness, Released,
    RuntimeError, TimedRunner, DOMAIN_LABEL, MANAGED_LABEL, MODEL_LABEL, SPEC_LABEL, STATE_DIR,
    WATCHDOG_SUBCOMMAND,
};
use harness::sidecar::RunOutput;
use proptest::prelude::*;
use proptest::test_runner::Config as ProptestConfig;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HANG_LIMIT: Duration = Duration::from_secs(120);
const PATIENCE: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_millis(20);
const NAP: &str = "297";

fn within_limit<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (sender, receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        let _ = sender.send(work());
    });
    match receiver.recv_timeout(limit) {
        Ok(value) => value,
        Err(RecvTimeoutError::Timeout) => panic!("hung: no result within {limit:?}"),
        Err(RecvTimeoutError::Disconnected) => match worker.join() {
            Err(payload) => std::panic::resume_unwind(payload),
            Ok(()) => panic!("worker ended without a result"),
        },
    }
}

fn within<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    within_limit(HANG_LIMIT, work)
}

fn eventually(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if condition() {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        thread::sleep(POLL);
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

fn map(items: &[(&str, &str)]) -> BTreeMap<String, String> {
    items
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

fn ok_output(stdout: &str) -> io::Result<RunOutput> {
    Ok(RunOutput {
        success: true,
        stdout: stdout.to_string(),
        stderr: String::new(),
    })
}

fn failed_output(stderr: &str) -> io::Result<RunOutput> {
    Ok(RunOutput {
        success: false,
        stdout: String::new(),
        stderr: stderr.to_string(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Call {
    program: String,
    args: Vec<String>,
    timeout: Duration,
}

#[derive(Default)]
struct ScriptedRunner {
    replies: Mutex<VecDeque<io::Result<RunOutput>>>,
    calls: Mutex<Vec<Call>>,
}

impl ScriptedRunner {
    fn replying(reply: io::Result<RunOutput>) -> Arc<Self> {
        let runner = Self::default();
        runner.replies.lock().unwrap().push_back(reply);
        Arc::new(runner)
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl TimedRunner for ScriptedRunner {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> io::Result<RunOutput> {
        self.calls.lock().unwrap().push(Call {
            program: program.to_string(),
            args: args.to_vec(),
            timeout,
        });
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(io::Error::other("unscripted runner call")))
    }
}

const COMMAND_TIMEOUT: Duration = Duration::from_secs(17);

fn with_reply<T: Send + 'static>(
    reply: io::Result<RunOutput>,
    act: impl FnOnce(&PodmanRuntime) -> T + Send + 'static,
) -> (T, Vec<Call>) {
    let runner = ScriptedRunner::replying(reply);
    let shared: Arc<dyn TimedRunner> = runner.clone();
    let value = within(move || act(&PodmanRuntime::new(shared, COMMAND_TIMEOUT)));
    (value, runner.calls())
}

fn only_podman_call(calls: &[Call]) -> Vec<String> {
    assert_eq!(calls.len(), 1, "expected exactly one command: {calls:?}");
    assert_eq!(calls[0].program, "podman");
    assert_eq!(calls[0].timeout, COMMAND_TIMEOUT);
    calls[0].args.clone()
}

fn scoped_run(replies: Vec<io::Result<RunOutput>>) -> (Result<(), RuntimeError>, Vec<Call>) {
    let runner = Arc::new(SequenceRunner {
        replies: Mutex::new(replies.into()),
        calls: Mutex::new(Vec::new()),
    });
    let shared: Arc<dyn TimedRunner> = runner.clone();
    let result = within(move || {
        PodmanRuntime::new(shared, COMMAND_TIMEOUT)
            .scoping_run()
            .run(&sample_launch())
    });
    let calls = runner.calls.lock().unwrap().clone();
    (result, calls)
}

struct SequenceRunner {
    replies: Mutex<VecDeque<io::Result<RunOutput>>>,
    calls: Mutex<Vec<Call>>,
}

impl TimedRunner for SequenceRunner {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> io::Result<RunOutput> {
        self.calls.lock().unwrap().push(Call {
            program: program.to_string(),
            args: args.to_vec(),
            timeout,
        });
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(io::Error::other("unscripted runner call")))
    }
}

fn reply(success: bool, stderr: &str) -> io::Result<RunOutput> {
    Ok(RunOutput {
        success,
        stdout: String::new(),
        stderr: stderr.to_string(),
    })
}

#[test]
fn c35_scoped_run_starts_podman_in_its_own_user_scope() {
    let (result, calls) = scoped_run(vec![reply(true, "")]);
    result.expect("run succeeds");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].program, "systemd-run");
    assert_eq!(calls[0].timeout, COMMAND_TIMEOUT);
    let mut expected = strings(&["--user", "--scope", "--collect", "--quiet", "--", "podman"]);
    expected.extend(expected_run_args(&sample_launch()));
    assert_eq!(calls[0].args, expected);
}

#[test]
fn c35_scoped_run_without_systemd_run_calls_podman_directly() {
    let missing = Err(io::Error::from(io::ErrorKind::NotFound));
    let (result, calls) = scoped_run(vec![missing, reply(true, "")]);
    result.expect("run succeeds");
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[1].program, "podman");
    assert_eq!(calls[1].args, expected_run_args(&sample_launch()));
}

#[test]
fn c35_scoped_run_never_retries_unscoped_after_other_failures() {
    let (failed, calls) = scoped_run(vec![reply(false, "Failed to connect to bus")]);
    assert!(
        matches!(failed, Err(RuntimeError::Failed { .. })),
        "{failed:?}"
    );
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (timed_out, calls) = scoped_run(vec![Err(io::Error::from(io::ErrorKind::TimedOut))]);
    assert!(
        matches!(timed_out, Err(RuntimeError::TimedOut(_))),
        "{timed_out:?}"
    );
    assert_eq!(calls.len(), 1, "{calls:?}");
}

#[test]
fn c35_scoped_run_keeps_podman_error_mapping() {
    let (taken, _) = scoped_run(vec![reply(false, "that name is already in use")]);
    assert!(
        matches!(taken, Err(RuntimeError::NameInUse(_))),
        "{taken:?}"
    );
}

fn sample_launch() -> Launch {
    Launch {
        name: "nanna-model-sample-0123".to_string(),
        image: "localhost/sample-server:latest".to_string(),
        labels: map(&[
            (SPEC_LABEL, "00112233aabbccdd"),
            (MANAGED_LABEL, "1"),
            (MODEL_LABEL, "sample:latest"),
            (DOMAIN_LABEL, "/run/user/4242/nanna-model-lifecycle"),
        ]),
        port: 8080,
        env: map(&[("ZED", "last"), ("ALPHA", "a=b c"), ("EMPTY", "")]),
        volumes: vec![
            NamedVolume {
                name: "weights".to_string(),
                target: "/models".to_string(),
                read_only: true,
            },
            NamedVolume {
                name: "cache.v1".to_string(),
                target: "/var/cache/server".to_string(),
                read_only: false,
            },
        ],
        devices: strings(&["nvidia.com/gpu=all", "/dev/kfd"]),
        command: strings(&["server", "--listen", "0.0.0.0:8080", "two words"]),
        heartbeat_ttl: Duration::from_secs(93),
        stop_grace: Duration::from_secs(7),
    }
}

fn expected_run_args(launch: &Launch) -> Vec<String> {
    let mut args = strings(&["run", "-d", "--rm", "--pull=never", "--name"]);
    args.push(launch.name.clone());
    for (key, value) in &launch.labels {
        args.push("--label".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push("-p".to_string());
    args.push(format!("127.0.0.1::{}", launch.port));
    args.extend(strings(&[
        "--tmpfs",
        "/run/nanna",
        "--stop-signal",
        "TERM",
        "--stop-timeout",
    ]));
    args.push(launch.stop_grace.as_secs().to_string());
    for device in &launch.devices {
        args.push("--device".to_string());
        args.push(device.clone());
    }
    for volume in &launch.volumes {
        let suffix = if volume.read_only { ":ro" } else { "" };
        args.push("--volume".to_string());
        args.push(format!("{}:{}{suffix}", volume.name, volume.target));
    }
    for (key, value) in &launch.env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args.extend(strings(&["--entrypoint", "/bin/sh"]));
    args.push(launch.image.clone());
    args.push("-c".to_string());
    args.push(deadman_script().to_string());
    args.push("nanna-deadman".to_string());
    args.push(launch.heartbeat_ttl.as_secs().to_string());
    args.push("/run/nanna".to_string());
    args.push(launch.stop_grace.as_secs().to_string());
    args.extend(launch.command.iter().cloned());
    args
}

#[test]
fn c35_state_dir_is_the_tmpfs_path() {
    assert_eq!(STATE_DIR, "/run/nanna");
    let (_, calls) = with_reply(ok_output("abc\n"), |runtime| runtime.run(&sample_launch()));
    let args = only_podman_call(&calls);
    assert!(args.windows(2).any(|w| w == ["--tmpfs", STATE_DIR]));
}

#[test]
fn c35_store_identity_arguments() {
    let (_, calls) = with_reply(ok_output("false /srv/graph\n"), |runtime| {
        runtime.store_identity()
    });
    assert_eq!(
        only_podman_call(&calls),
        strings(&[
            "info",
            "--format",
            "{{.Host.ServiceIsRemote}} {{.Store.GraphRoot}}"
        ])
    );
}

#[test]
fn c35_inspect_arguments() {
    let (_, calls) = with_reply(failed_output(NO_SUCH_INSPECT), |runtime| {
        runtime.inspect("nanna-model-x")
    });
    assert_eq!(
        only_podman_call(&calls),
        strings(&[
            "inspect",
            "--type",
            "container",
            "--format",
            "json",
            "nanna-model-x"
        ])
    );
}

#[test]
fn c35_list_arguments() {
    let (_, calls) = with_reply(ok_output("[]\n"), |runtime| {
        runtime.list("/run/user/4242/nanna-model-lifecycle")
    });
    assert_eq!(
        only_podman_call(&calls),
        strings(&[
            "ps",
            "--all",
            "--filter",
            "label=nanna.model-lifecycle.domain=/run/user/4242/nanna-model-lifecycle",
            "--format",
            "json"
        ])
    );
}

#[test]
fn c35_heartbeat_arguments() {
    let (_, calls) = with_reply(ok_output("alive\n"), |runtime| {
        runtime.heartbeat("deadbeef")
    });
    let args = only_podman_call(&calls);
    assert_eq!(
        args,
        strings(&[
            "exec",
            "deadbeef",
            "/bin/sh",
            "-c",
            heartbeat_script(),
            "nanna-heartbeat",
            "/run/nanna"
        ])
    );
}

#[test]
fn c35_remove_arguments() {
    let (_, calls) = with_reply(ok_output("deadbeef\n"), |runtime| {
        runtime.remove("deadbeef", Duration::from_secs(23))
    });
    assert_eq!(
        only_podman_call(&calls),
        strings(&[
            "rm",
            "--force",
            "--ignore",
            "--volumes",
            "--time",
            "23",
            "deadbeef"
        ])
    );
}

#[test]
fn c35_remove_with_zero_grace() {
    let (_, calls) = with_reply(ok_output(""), |runtime| {
        runtime.remove("id0", Duration::ZERO)
    });
    assert_eq!(
        only_podman_call(&calls),
        strings(&[
            "rm",
            "--force",
            "--ignore",
            "--volumes",
            "--time",
            "0",
            "id0"
        ])
    );
}

#[test]
fn c35_run_arguments_in_full() {
    let (_, calls) = with_reply(ok_output("abc\n"), |runtime| runtime.run(&sample_launch()));
    let expected = expected_run_args(&sample_launch());
    assert_eq!(only_podman_call(&calls), expected);
}

#[test]
fn c35_run_without_optional_groups() {
    let mut launch = sample_launch();
    launch.env.clear();
    launch.volumes.clear();
    launch.devices.clear();
    let given = launch.clone();
    let (_, calls) = with_reply(ok_output("abc\n"), move |runtime| runtime.run(&given));
    let args = only_podman_call(&calls);
    assert_eq!(args, expected_run_args(&launch));
    for flag in ["--env", "--volume", "--device"] {
        assert!(!args.iter().any(|arg| arg == flag), "{flag} present");
    }
}

#[test]
fn c35_run_keeps_flag_like_command_words_after_the_image() {
    let mut launch = sample_launch();
    launch.command = strings(&["server", "--privileged", "--replace", "", "-v", "/:/host:z"]);
    let given = launch.clone();
    let (_, calls) = with_reply(ok_output("abc\n"), move |runtime| runtime.run(&given));
    let args = only_podman_call(&calls);
    assert!(args.ends_with(&launch.command));
    assert_eq!(args, expected_run_args(&launch));
}

#[test]
fn c35_every_operation_uses_the_configured_timeout() {
    for (label, operation) in operations() {
        let runner = ScriptedRunner::replying(failed_output(UNRELATED));
        let shared: Arc<dyn TimedRunner> = runner.clone();
        let timeout = Duration::from_millis(3_250);
        within(move || discard(operation(&PodmanRuntime::new(shared, timeout))));
        let calls = runner.calls();
        assert_eq!(calls.len(), 1, "{label}: {calls:?}");
        assert_eq!(calls[0].timeout, timeout, "{label}");
    }
}

const SYSTEM_MODE: &str = "NANNA_C35_SYSTEM_MODE";
const SYSTEM_LOG: &str = "NANNA_C35_SYSTEM_LOG";

fn run_with_fake_podman(test: &str, mode: &str, body: &str) -> String {
    let scratch = Scratch::new();
    let bin = scratch.path("bin");
    fs::create_dir_all(&bin).unwrap();
    write_executable(&bin.join("podman"), body);
    let log = scratch.path("child.log");
    let sink = fs::File::create(&log).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(SYSTEM_MODE, mode)
        .env(SYSTEM_LOG, scratch.dir.path())
        .env("PATH", format!("{}:{path}", bin.display()))
        .stdin(Stdio::null())
        .stdout(sink.try_clone().unwrap())
        .stderr(sink);
    let mut child = Reaped(command.spawn().unwrap());
    let status = child.finish(HANG_LIMIT + PATIENCE);
    for pid in read_pids(&scratch.path("podman.pid")) {
        kill_if_ours(pid, &scratch.text("bin"));
    }
    let output = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        status.is_some_and(|status| status.success()),
        "system adapter run failed:\n{output}"
    );
    assert!(output.contains("1 passed"), "{output}");
    fs::read_to_string(scratch.path("argv")).unwrap_or_default()
}

#[test]
fn c35_system_adapter_runs_podman_from_the_path() {
    if std::env::var(SYSTEM_MODE).as_deref() == Ok("answer") {
        let identity = within(|| PodmanRuntime::system().store_identity());
        assert_eq!(identity.unwrap(), "/fake/graph");
        return;
    }
    let argv = run_with_fake_podman(
        "c35_system_adapter_runs_podman_from_the_path",
        "answer",
        "#!/bin/sh\nprintf '<%s>' \"$@\" >> \"$NANNA_C35_SYSTEM_LOG/argv\"\necho 'false /fake/graph'\n",
    );
    assert_eq!(
        argv,
        "<info><--format><{{.Host.ServiceIsRemote}} {{.Store.GraphRoot}}>"
    );
}

#[test]
fn c35_system_adapter_times_commands_out_after_sixty_seconds() {
    if std::env::var(SYSTEM_MODE).as_deref() == Ok("hang") {
        let start = Instant::now();
        let answer = within(|| PodmanRuntime::system().store_identity());
        let elapsed = start.elapsed();
        assert!(
            matches!(answer, Err(RuntimeError::TimedOut(_))),
            "{answer:?}"
        );
        assert!(elapsed >= Duration::from_secs(59), "early: {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(60) + PATIENCE,
            "late: {elapsed:?}"
        );
        return;
    }
    let body = format!(
        "#!/bin/sh\necho $$ > \"$NANNA_C35_SYSTEM_LOG/podman.pid\"\nexec '{}' {NAP}\n",
        real_sleep()
    );
    run_with_fake_podman(
        "c35_system_adapter_times_commands_out_after_sixty_seconds",
        "hang",
        &body,
    );
}

fn arbitrary_launch() -> impl Strategy<Value = Launch> {
    let labels = proptest::collection::btree_map("[a-z.]{1,12}", "[a-z0-9 =:/]{0,12}", 0..5);
    let env = proptest::collection::btree_map("[A-Z_]{1,8}", "[ -~]{0,12}", 0..5);
    let volumes = proptest::collection::vec(
        (
            "[A-Za-z0-9][A-Za-z0-9_.-]{0,10}",
            "/[a-z]{1,10}",
            any::<bool>(),
        )
            .prop_map(|(name, target, read_only)| NamedVolume {
                name,
                target,
                read_only,
            }),
        0..4,
    );
    let devices = proptest::collection::vec("[a-z]{1,8}=[a-z0-9]{1,4}", 0..4);
    let command = proptest::collection::vec("[ -~]{1,10}", 1..5);
    (
        ("[a-z][a-z0-9-]{0,20}", "[a-z][a-z0-9./:-]{0,20}", 1u16..),
        (labels, env, volumes, devices, command),
        (1u64..100_000, 0u64..10_000),
    )
        .prop_map(
            |((name, image, port), (labels, env, volumes, devices, command), (ttl, grace))| {
                Launch {
                    name,
                    image,
                    labels,
                    port,
                    env,
                    volumes,
                    devices,
                    command,
                    heartbeat_ttl: Duration::from_secs(ttl),
                    stop_grace: Duration::from_secs(grace),
                }
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn c35_run_arguments_hold_for_any_launch(launch in arbitrary_launch()) {
        let given = launch.clone();
        let (_, calls) = with_reply(ok_output("abc\n"), move |runtime| runtime.run(&given));
        let args = only_podman_call(&calls);
        prop_assert_eq!(&args, &expected_run_args(&launch));
        let image_at = args.iter().position(|arg| arg == "--entrypoint").unwrap() + 2;
        let options = &args[..image_at];
        for forbidden in ["--replace", "--restart", "--privileged"] {
            prop_assert!(!options.iter().any(|arg| arg.starts_with(forbidden)));
        }
        for pair in options.windows(2).filter(|pair| pair[0] == "--volume") {
            prop_assert!(!pair[1].starts_with('/'));
            prop_assert!(!pair[1].ends_with(":z") && !pair[1].ends_with(":Z"));
            prop_assert!(!pair[1].contains(".sock:"));
        }
    }

    #[test]
    fn c36_unrecognised_status_is_unknown(status in "[A-Za-z_-]{0,16}") {
        let known = [
            "running", "paused", "created", "configured", "initialized", "exited",
            "stopped", "stopping", "removing", "dead",
        ];
        prop_assume!(!known.contains(&status.as_str()));
        let record = inspect_ok(&inspect_json(&status, "{}", "{}"));
        prop_assert_eq!(record.state, ContainerState::Unknown(status));
    }

    #[test]
    fn c36_any_graph_root_is_returned_verbatim(root in "/[a-zA-Z0-9_.-]{1,12}(/[a-zA-Z0-9_. -]{0,10}[a-zA-Z0-9_]){0,3}") {
        let reply = ok_output(&format!("false {root}\n"));
        let (answer, _) = with_reply(reply, |runtime| runtime.store_identity());
        prop_assert_eq!(answer.unwrap(), root);
    }
}

const NO_SUCH_INSPECT: &str = "Error: no such container \"nanna-lc-probe-2905548-9046\"\n";
const NO_SUCH_EXEC: &str = "Error: no container with name or ID \"nanna-lc-probe-2905548-9046\" found: no such container\n";
const STATE_IMPROPER: &str =
    "Error: can only create exec sessions on running containers: container state improper\n";
const IN_USE: &str = "Error: creating container storage: the container name \"nanna-model-sample-0123\" is already in use by b99e9a9d68e643967712fbf7a7642f42294505ccd03bd67878fe1822c39b1f05. You have to remove that container to be able to reuse that name: that name is already in use, or use --replace to instruct Podman to do so.\n";
const IMAGE_NOT_KNOWN: &str = "Error: localhost/sample-server:latest: image not known\n";
const UNRELATED: &str = "Error: cannot connect to the storage: database is locked\n";
const STOP_WARNING: &str = "time=\"2026-11-28T13:56:12+01:00\" level=warning msg=\"StopSignal SIGTERM failed to stop container nanna-lc-probe-2918559-23532 in 1 seconds, resorting to SIGKILL\"\n";
const ID: &str = "b99e9a9d68e643967712fbf7a7642f42294505ccd03bd67878fe1822c39b1f05";
const PUBLISHED: &str = r#"{"18080/tcp": [{"HostIp": "127.0.0.1", "HostPort": "46629"}]}"#;

fn inspect_json(status: &str, labels: &str, ports: &str) -> String {
    format!(
        r#"[
  {{
    "Id": "{ID}",
    "Created": "2026-11-28T13:56:10.1+01:00",
    "Path": "/bin/sh",
    "State": {{
      "OciVersion": "1.3.0",
      "Status": "{status}",
      "Running": false,
      "Paused": false,
      "Dead": false,
      "Pid": 2920356,
      "ExitCode": 0,
      "FinishedAt": "0001-01-01T00:00:00Z"
    }},
    "Name": "nanna-model-sample-0123",
    "Config": {{
      "Hostname": "b99e9a9d68e6",
      "Env": ["container=podman"],
      "Labels": {labels},
      "StopTimeout": 1
    }},
    "NetworkSettings": {{
      "EndpointID": "",
      "Gateway": "",
      "IPAddress": "",
      "Ports": {ports},
      "SandboxKey": "/run/user/1000/netns/netns-5cbde3e5"
    }}
  }}
]
"#
    )
}

fn inspect_ok(json: &str) -> ContainerRecord {
    let (answer, _) = with_reply(ok_output(json), |runtime| {
        runtime.inspect("nanna-model-sample-0123")
    });
    answer
        .expect("inspect succeeds")
        .expect("container is present")
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

#[test]
fn c36_info_local_yields_graph_root() {
    let (answer, _) = with_reply(
        ok_output("false /home/user/.local/share/containers/storage\n"),
        |runtime| runtime.store_identity(),
    );
    assert_eq!(
        answer.unwrap(),
        "/home/user/.local/share/containers/storage"
    );
}

#[test]
fn c36_info_remote_is_refused() {
    let (answer, _) = with_reply(ok_output("true /var/lib/containers/storage\n"), |runtime| {
        runtime.store_identity()
    });
    assert!(matches!(answer, Err(RuntimeError::Remote)), "{answer:?}");
}

#[test]
fn c36_info_unreadable_is_parse() {
    for stdout in [
        "",
        "\n",
        "maybe /srv/graph\n",
        "false\n",
        "false \n",
        "/srv/graph\n",
    ] {
        let (answer, _) = with_reply(ok_output(stdout), |runtime| runtime.store_identity());
        assert!(
            matches!(answer, Err(RuntimeError::Parse(_))),
            "{stdout:?} gave {answer:?}"
        );
    }
}

#[test]
fn c36_inspect_reads_the_real_record() {
    let labels = r#"{"nanna.model-lifecycle.managed": "1", "nanna.model-lifecycle.domain": "/tmp/d", "other": "x=y"}"#;
    let record = inspect_ok(&inspect_json("running", labels, PUBLISHED));
    assert_eq!(
        record,
        ContainerRecord {
            id: ID.to_string(),
            name: "nanna-model-sample-0123".to_string(),
            state: ContainerState::Running,
            labels: map(&[
                (MANAGED_LABEL, "1"),
                (DOMAIN_LABEL, "/tmp/d"),
                ("other", "x=y")
            ]),
            endpoint: Some(loopback(46629)),
        }
    );
}

#[test]
fn c36_inspect_reads_element_zero() {
    let first = inspect_json("running", "{}", PUBLISHED);
    let second = inspect_json("exited", "{}", "{}").replace(ID, "ffff");
    let joined = format!(
        "{},{}",
        first.trim_end().trim_end_matches(']'),
        second.trim_start().trim_start_matches('[')
    );
    let record = inspect_ok(&joined);
    assert_eq!(record.id, ID);
    assert_eq!(record.state, ContainerState::Running);
}

#[test]
fn c36_inspect_null_labels_are_empty() {
    let record = inspect_ok(&inspect_json("created", "null", r#"{"9000/tcp": null}"#));
    assert!(record.labels.is_empty());
    assert_eq!(record.state, ContainerState::Stopped);
    assert_eq!(record.endpoint, None);
}

#[test]
fn c36_inspect_missing_container_is_none() {
    for stderr in [
        NO_SUCH_INSPECT,
        "Error: no such object: \"nanna-model-x\"\n",
    ] {
        let reply = Ok(RunOutput {
            success: false,
            stdout: "[]\n".to_string(),
            stderr: stderr.to_string(),
        });
        let (answer, _) = with_reply(reply, |runtime| runtime.inspect("nanna-model-x"));
        assert!(matches!(answer, Ok(None)), "{stderr:?} gave {answer:?}");
    }
}

#[test]
fn c36_status_table() {
    let table = [
        ("running", ContainerState::Running),
        ("paused", ContainerState::Paused),
        ("created", ContainerState::Stopped),
        ("configured", ContainerState::Stopped),
        ("initialized", ContainerState::Stopped),
        ("exited", ContainerState::Stopped),
        ("stopped", ContainerState::Stopped),
        ("stopping", ContainerState::Stopped),
        ("removing", ContainerState::Stopped),
        ("dead", ContainerState::Stopped),
        (
            "restarting",
            ContainerState::Unknown("restarting".to_string()),
        ),
        ("unknown", ContainerState::Unknown("unknown".to_string())),
    ];
    for (status, state) in table {
        let record = inspect_ok(&inspect_json(status, "{}", "{}"));
        assert_eq!(record.state, state, "status {status}");
    }
}

#[test]
fn c36_endpoint_prefers_the_loopback_binding() {
    let ports = r#"{"8080/tcp": [
        {"HostIp": "0.0.0.0", "HostPort": "1111"},
        {"HostIp": "::1", "HostPort": "2222"},
        {"HostIp": "127.0.0.1", "HostPort": "3333"}
    ]}"#;
    let record = inspect_ok(&inspect_json("running", "{}", ports));
    assert_eq!(record.endpoint, Some(loopback(3333)));
}

#[test]
fn c36_endpoint_skips_unbound_exposed_ports() {
    let ports = r#"{"22/tcp": null, "8080/tcp": [{"HostIp": "127.0.0.1", "HostPort": "40001"}], "9000/tcp": null}"#;
    let record = inspect_ok(&inspect_json("running", "{}", ports));
    assert_eq!(record.endpoint, Some(loopback(40001)));
}

#[test]
fn c36_endpoint_is_none_without_a_loopback_binding() {
    for ports in [
        "{}",
        "null",
        r#"{"8080/tcp": null}"#,
        r#"{"8080/tcp": []}"#,
        r#"{"8080/tcp": [{"HostIp": "0.0.0.0", "HostPort": "1111"}]}"#,
        r#"{"8080/tcp": [{"HostIp": "", "HostPort": "1111"}]}"#,
        r#"{"8080/tcp": [{"HostIp": "192.168.1.4", "HostPort": "1111"}]}"#,
        r#"{"8080/tcp": [{"HostIp": "::1", "HostPort": "1111"}]}"#,
    ] {
        let record = inspect_ok(&inspect_json("running", "{}", ports));
        assert_eq!(record.endpoint, None, "ports {ports}");
    }
}

#[test]
fn c36_inspect_unreadable_is_parse() {
    for stdout in ["not json", "{}", "[{}]", "[{\"Id\": 5}]", "[{\"Id\": \"a\""] {
        let (answer, _) = with_reply(ok_output(stdout), |runtime| runtime.inspect("n"));
        assert!(
            matches!(answer, Err(RuntimeError::Parse(_))),
            "{stdout:?} gave {answer:?}"
        );
    }
}

fn ps_entry(id: &str, names: &str) -> String {
    format!(
        r#"{{"AutoRemove": true, "Command": ["-c", "sleep 60"], "CreatedAt": "Less than a second ago", "ExitedAt": -62135596800, "Id": "{id}", "Image": "docker.io/library/alpine:latest", "Labels": {{"nanna.model-lifecycle.managed": "1"}}, "Mounts": ["/run/nanna"], "Names": {names}, "Namespaces": {{}}, "Networks": [], "Pod": "", "Ports": [{{"host_ip": "127.0.0.1", "container_port": 18080, "host_port": 46629, "range": 1, "protocol": "tcp"}}], "Size": null, "State": "running", "Status": "Up Less than a second", "Created": 1795870570}}"#
    )
}

#[test]
fn c36_list_returns_each_first_name() {
    let json = format!(
        "[\n  {},\n  {}\n]\n",
        ps_entry("a", r#"["nanna-model-one", "alias-one"]"#),
        ps_entry("b", r#"["nanna-model-two"]"#)
    );
    let (answer, _) = with_reply(ok_output(&json), |runtime| runtime.list("/d"));
    let mut names = answer.unwrap();
    names.sort();
    assert_eq!(names, strings(&["nanna-model-one", "nanna-model-two"]));
}

#[test]
fn c36_list_empty_is_empty() {
    let (answer, _) = with_reply(ok_output("[]\n"), |runtime| runtime.list("/d"));
    assert!(answer.unwrap().is_empty());
}

#[test]
fn c36_list_unreadable_is_parse() {
    for stdout in ["not json", "{}", "[{\"Names\": \"flat\"}]", "[{"] {
        let (answer, _) = with_reply(ok_output(stdout), |runtime| runtime.list("/d"));
        assert!(
            matches!(answer, Err(RuntimeError::Parse(_))),
            "{stdout:?} gave {answer:?}"
        );
    }
}

fn heartbeat_with(reply: io::Result<RunOutput>) -> Result<Heartbeat, RuntimeError> {
    with_reply(reply, |runtime| runtime.heartbeat(ID)).0
}

#[test]
fn c36_heartbeat_alive_and_expired() {
    assert_eq!(
        heartbeat_with(ok_output("alive\n")).unwrap(),
        Heartbeat::Alive
    );
    assert_eq!(
        heartbeat_with(ok_output("expired\n")).unwrap(),
        Heartbeat::Expired
    );
}

#[test]
fn c36_heartbeat_missing_or_improper_container_is_gone() {
    for stderr in [NO_SUCH_EXEC, STATE_IMPROPER] {
        let answer = heartbeat_with(failed_output(stderr));
        assert!(
            matches!(answer, Ok(Heartbeat::Gone)),
            "{stderr:?} gave {answer:?}"
        );
    }
}

#[test]
fn c36_heartbeat_unreadable_is_parse() {
    for stdout in ["", "\n", "dead\n", "alive expired\n", "not alive\n"] {
        let answer = heartbeat_with(ok_output(stdout));
        assert!(
            matches!(answer, Err(RuntimeError::Parse(_))),
            "{stdout:?} gave {answer:?}"
        );
    }
}

#[test]
fn c36_run_success() {
    let (answer, _) = with_reply(ok_output(&format!("{ID}\n")), |runtime| {
        runtime.run(&sample_launch())
    });
    assert!(answer.is_ok(), "{answer:?}");
}

#[test]
fn c36_run_name_in_use() {
    let (answer, _) = with_reply(failed_output(IN_USE), |runtime| {
        runtime.run(&sample_launch())
    });
    match answer {
        Err(RuntimeError::NameInUse(name)) => assert_eq!(name, "nanna-model-sample-0123"),
        other => panic!("expected NameInUse, got {other:?}"),
    }
}

#[test]
fn c36_run_image_not_known() {
    let (answer, _) = with_reply(failed_output(IMAGE_NOT_KNOWN), |runtime| {
        runtime.run(&sample_launch())
    });
    match answer {
        Err(RuntimeError::ImageMissing(image)) => {
            assert_eq!(image, "localhost/sample-server:latest")
        }
        other => panic!("expected ImageMissing, got {other:?}"),
    }
}

#[test]
fn c36_remove_succeeds_despite_a_stop_warning() {
    let reply = Ok(RunOutput {
        success: true,
        stdout: format!("{ID}\n"),
        stderr: STOP_WARNING.to_string(),
    });
    let (answer, _) = with_reply(reply, |runtime| runtime.remove(ID, Duration::from_secs(1)));
    assert!(answer.is_ok(), "{answer:?}");
}

type Operation = fn(&PodmanRuntime) -> Result<(), RuntimeError>;

fn operations() -> [(&'static str, Operation); 6] {
    [
        ("store_identity", |r| r.store_identity().map(drop)),
        ("inspect", |r| r.inspect("n").map(drop)),
        ("list", |r| r.list("/d").map(drop)),
        ("heartbeat", |r| r.heartbeat("i").map(drop)),
        ("run", |r| r.run(&sample_launch())),
        ("remove", |r| r.remove("i", Duration::from_secs(1))),
    ]
}

#[test]
fn c36_other_failures_are_failed_with_stderr() {
    for (label, operation) in operations() {
        let (answer, _) = with_reply(failed_output(UNRELATED), operation);
        match answer {
            Err(RuntimeError::Failed { stderr, .. }) => {
                assert!(stderr.contains("database is locked"), "{label}: {stderr}")
            }
            other => panic!("{label}: expected Failed, got {other:?}"),
        }
    }
}

#[test]
fn c36_runner_timeout_is_timed_out() {
    for (label, operation) in operations() {
        let reply = Err(io::Error::new(io::ErrorKind::TimedOut, "deadline"));
        let (answer, calls) = with_reply(reply, operation);
        assert!(
            matches!(answer, Err(RuntimeError::TimedOut(_))),
            "{label}: {answer:?}"
        );
        assert_eq!(calls.len(), 1, "{label}");
    }
}

#[test]
fn c36_other_runner_errors_are_not_timeouts() {
    for (label, operation) in operations() {
        let reply = Err(io::Error::new(io::ErrorKind::NotFound, "no podman"));
        let (answer, _) = with_reply(reply, operation);
        assert!(
            matches!(
                answer,
                Err(RuntimeError::Io(_) | RuntimeError::Failed { .. })
            ),
            "{label}: {answer:?}"
        );
    }
}

fn plausible_stdout(label: &str) -> String {
    match label {
        "store_identity" => "false /srv/graph\n".to_string(),
        "inspect" => inspect_json("running", "{}", PUBLISHED),
        "list" => "[]\n".to_string(),
        "heartbeat" => "alive\n".to_string(),
        _ => format!("{ID}\n"),
    }
}

#[test]
fn c36_a_failed_command_is_failed_whatever_it_printed() {
    for (label, operation) in operations() {
        for stdout in [plausible_stdout(label), "[]\n".to_string()] {
            let reply = Ok(RunOutput {
                success: false,
                stdout,
                stderr: UNRELATED.to_string(),
            });
            let (answer, calls) = with_reply(reply, operation);
            assert!(
                matches!(answer, Err(RuntimeError::Failed { .. })),
                "{label}: {answer:?}"
            );
            assert_eq!(calls.len(), 1, "{label}: {calls:?}");
        }
    }
}

#[test]
fn c36_warnings_on_stderr_do_not_spoil_a_success() {
    for (label, operation) in operations() {
        let reply = Ok(RunOutput {
            success: true,
            stdout: plausible_stdout(label),
            stderr: STOP_WARNING.to_string(),
        });
        let (answer, calls) = with_reply(reply, operation);
        assert!(answer.is_ok(), "{label}: {answer:?}");
        assert_eq!(calls.len(), 1, "{label}: {calls:?}");
    }
}

#[test]
fn c36_error_texts_only_map_for_their_own_operation() {
    let table: [(&str, &[&str]); 5] = [
        (IN_USE, &["run"]),
        (IMAGE_NOT_KNOWN, &["run"]),
        (STATE_IMPROPER, &["heartbeat"]),
        (NO_SUCH_EXEC, &["heartbeat", "inspect"]),
        (NO_SUCH_INSPECT, &["heartbeat", "inspect"]),
    ];
    for (stderr, mapped) in table {
        for (label, operation) in operations() {
            if mapped.contains(&label) {
                continue;
            }
            let (answer, calls) = with_reply(failed_output(stderr), operation);
            assert!(
                matches!(answer, Err(RuntimeError::Failed { .. })),
                "{label} with {stderr:?}: {answer:?}"
            );
            assert_eq!(calls.len(), 1, "{label}: {calls:?}");
        }
    }
}

#[test]
fn c36_mapped_failures_issue_no_further_command() {
    let (_, calls) = with_reply(failed_output(IN_USE), |r| r.run(&sample_launch()));
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (_, calls) = with_reply(failed_output(IMAGE_NOT_KNOWN), |r| r.run(&sample_launch()));
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (_, calls) = with_reply(failed_output(NO_SUCH_INSPECT), |r| r.inspect("n"));
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (_, calls) = with_reply(failed_output(STATE_IMPROPER), |r| r.heartbeat("i"));
    assert_eq!(calls.len(), 1, "{calls:?}");
}

#[test]
fn c36_a_port_already_in_use_is_not_a_name_conflict() {
    let stderr = "Error: rootlessport listen tcp 127.0.0.1:40001: bind: address already in use\n";
    let (answer, _) = with_reply(failed_output(stderr), |runtime| {
        runtime.run(&sample_launch())
    });
    assert!(
        matches!(answer, Err(RuntimeError::Failed { .. })),
        "{answer:?}"
    );
}

#[test]
fn c36_info_keeps_spaces_and_words_in_the_root() {
    for root in [
        "/home/a b/storage",
        "/home/true/storage",
        "/srv/false true/x",
    ] {
        let reply = ok_output(&format!("false {root}\n"));
        let (answer, _) = with_reply(reply, |runtime| runtime.store_identity());
        assert_eq!(answer.unwrap(), root);
    }
}

#[test]
fn c36_inspect_takes_the_name_and_id_from_the_record() {
    let reply = ok_output(&inspect_json("running", "{}", "{}"));
    let (answer, _) = with_reply(reply, |runtime| runtime.inspect("some-other-handle"));
    let record = answer.unwrap().expect("present");
    assert_eq!(record.name, "nanna-model-sample-0123");
    assert_eq!(record.id, ID);
}

#[test]
fn c36_status_is_matched_exactly() {
    for status in ["Running", "RUNNING", "Paused", "Exited", "running ", ""] {
        let record = inspect_ok(&inspect_json(status, "{}", "{}"));
        assert_eq!(
            record.state,
            ContainerState::Unknown(status.to_string()),
            "status {status:?}"
        );
    }
}

#[test]
fn c36_endpoint_searches_every_port_for_the_loopback_binding() {
    let ports = r#"{
        "22/tcp": [{"HostIp": "0.0.0.0", "HostPort": "1111"}],
        "8080/tcp": [{"HostIp": "127.0.0.1", "HostPort": "40002"}],
        "9000/tcp": [{"HostIp": "::1", "HostPort": "2222"}]
    }"#;
    let record = inspect_ok(&inspect_json("running", "{}", ports));
    assert_eq!(record.endpoint, Some(loopback(40002)));
}

#[test]
fn c36_inspect_without_id_name_or_status_is_parse() {
    let full = inspect_json("running", "{}", "{}");
    for key in ["State", "Status", "Id", "Name"] {
        let broken = full.replace(&format!("\"{key}\":"), "\"Other\":");
        assert_ne!(broken, full, "{key}");
        let (answer, _) = with_reply(ok_output(&broken), |runtime| runtime.inspect("n"));
        assert!(
            matches!(answer, Err(RuntimeError::Parse(_))),
            "without {key}: {answer:?}"
        );
    }
}

#[test]
fn c36_list_entry_without_a_readable_name_is_parse() {
    for stdout in ["[{}]", "[{\"Names\": [5]}]", "[{\"Id\": \"a\"}]"] {
        let (answer, _) = with_reply(ok_output(stdout), |runtime| runtime.list("/d"));
        assert!(
            matches!(answer, Err(RuntimeError::Parse(_))),
            "{stdout:?} gave {answer:?}"
        );
    }
}

fn stat_fields(pid: i32) -> Option<Vec<String>> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    Some(rest.split_whitespace().map(str::to_string).collect())
}

fn gone_or_zombie(pid: i32) -> bool {
    stat_fields(pid).is_none_or(|fields| matches!(fields[0].as_str(), "Z" | "X"))
}

fn read_pids(path: &Path) -> Vec<i32> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect()
}

fn kill_if_ours(pid: i32, marker: &str) {
    if pid <= 1 || pid == std::process::id() as i32 {
        return;
    }
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
    if cmdline.contains(marker) || cmdline.trim_end().ends_with(&format!(" {NAP}")) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

struct Scratch {
    dir: tempfile::TempDir,
}

impl Scratch {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_str().unwrap().to_string()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let marker = self.dir.path().to_str().unwrap_or_default().to_string();
        let entries = fs::read_dir(self.dir.path())
            .into_iter()
            .flatten()
            .flatten();
        for entry in entries {
            if entry.path().extension().is_some_and(|ext| ext == "pid") {
                for pid in read_pids(&entry.path()) {
                    kill_if_ours(pid, &marker);
                }
            }
        }
    }
}

fn deadline_run(args: Vec<String>, timeout: Duration) -> io::Result<RunOutput> {
    within_limit(Duration::from_secs(90), move || {
        DeadlineRunner.run("/bin/sh", &args, timeout)
    })
}

fn shell(script: &str, extra: &[&str]) -> Vec<String> {
    let mut args = strings(&["-c", script]);
    args.extend(strings(extra));
    args
}

fn real_sleep() -> String {
    which::which("sleep")
        .expect("sleep is installed")
        .to_str()
        .unwrap()
        .to_string()
}

const LONG: Duration = Duration::from_secs(60);

#[test]
fn c37_captures_both_streams_on_success() {
    let output = deadline_run(shell("printf out; printf err >&2", &[]), LONG).unwrap();
    assert_eq!(
        output,
        RunOutput {
            success: true,
            stdout: "out".to_string(),
            stderr: "err".to_string()
        }
    );
}

#[test]
fn c37_nonzero_exit_is_an_unsuccessful_output() {
    let output = deadline_run(shell("printf why >&2; exit 3", &[]), LONG).unwrap();
    assert!(!output.success);
    assert_eq!(output.stderr, "why");
    assert_eq!(output.stdout, "");
}

#[test]
fn c37_child_killed_by_a_signal_is_unsuccessful() {
    let output = deadline_run(shell("kill -KILL $$", &[]), LONG).unwrap();
    assert!(!output.success);
}

#[test]
fn c37_arguments_pass_through_verbatim() {
    let args = shell(
        "printf '<%s>' \"$@\"",
        &["zero", "a b", "$HOME", "*", "", "--flag"],
    );
    let output = deadline_run(args, LONG).unwrap();
    assert_eq!(output.stdout, "<a b><$HOME><*><><--flag>");
}

#[test]
fn c37_missing_program_is_an_error_but_not_a_timeout() {
    let scratch = Scratch::new();
    let program = scratch.text("no-such-program");
    let result = within(move || DeadlineRunner.run(&program, &[], LONG));
    let error = result.expect_err("spawn must fail");
    assert_ne!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn c37_child_leads_its_own_process_group() {
    let script =
        "read -r line < /proc/$$/stat; rest=${line##*) }; set -- $rest; printf '%s %s' $$ \"$3\"";
    let output = deadline_run(shell(script, &[]), LONG).unwrap();
    let words: Vec<i32> = output
        .stdout
        .split_whitespace()
        .map(|word| word.parse().unwrap())
        .collect();
    assert_eq!(words.len(), 2, "{output:?}");
    assert_eq!(words[0], words[1], "child is not its group leader");
    assert_ne!(words[1], unsafe { libc::getpgrp() });
}

#[test]
fn c37_timeout_kills_and_reaps_the_whole_group() {
    let scratch = Scratch::new();
    let pids = scratch.text("tree.pid");
    let script = "echo $$ > \"$1\"; \"$2\" 297 & echo $! >> \"$1\"; wait";
    let args = shell(script, &["tree", &pids, &real_sleep()]);
    let start = Instant::now();
    let result = deadline_run(args, Duration::from_secs(3));
    let elapsed = start.elapsed();
    let error = result.expect_err("the command must time out");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(elapsed >= Duration::from_secs(3), "early: {elapsed:?}");
    assert!(elapsed < PATIENCE, "late: {elapsed:?}");
    let recorded = read_pids(Path::new(&pids));
    assert_eq!(recorded.len(), 2, "child did not start: {recorded:?}");
    assert!(
        stat_fields(recorded[0]).is_none(),
        "direct child was not reaped"
    );
    assert!(
        eventually(PATIENCE, || gone_or_zombie(recorded[1])),
        "grandchild survived"
    );
}

#[test]
fn c37_timeout_kills_a_group_that_ignores_term() {
    let scratch = Scratch::new();
    let pids = scratch.text("stubborn.pid");
    let script = "trap '' TERM INT HUP; echo $$ > \"$1\"; \"$2\" 297 & echo $! >> \"$1\"; wait";
    let args = shell(script, &["stubborn", &pids, &real_sleep()]);
    let result = deadline_run(args, Duration::from_secs(3));
    assert_eq!(
        result.expect_err("must time out").kind(),
        io::ErrorKind::TimedOut
    );
    let recorded = read_pids(Path::new(&pids));
    assert_eq!(recorded.len(), 2, "child did not start: {recorded:?}");
    for pid in recorded {
        assert!(
            eventually(PATIENCE, || gone_or_zombie(pid)),
            "{pid} survived"
        );
    }
}

#[test]
fn c37_endless_output_still_times_out() {
    let scratch = Scratch::new();
    let pids = scratch.text("chatty.pid");
    let script = "echo $$ > \"$1\"; while :; do echo chatter; echo noise >&2; done";
    let args = shell(script, &[&scratch.text("chatty"), &pids]);
    let result = deadline_run(args, Duration::from_secs(2));
    assert_eq!(
        result.expect_err("must time out").kind(),
        io::ErrorKind::TimedOut
    );
    for pid in read_pids(Path::new(&pids)) {
        assert!(
            eventually(PATIENCE, || gone_or_zombie(pid)),
            "{pid} survived"
        );
    }
}

#[test]
fn c37_pipe_held_by_a_grandchild_does_not_outlast_the_timeout() {
    let scratch = Scratch::new();
    let pids = scratch.text("orphan.pid");
    let script = "\"$2\" 297 & echo $! > \"$1\"; exit 0";
    let args = shell(script, &["orphan", &pids, &real_sleep()]);
    let start = Instant::now();
    let result = deadline_run(args, Duration::from_secs(3));
    assert!(start.elapsed() < PATIENCE);
    match result {
        Ok(output) => assert!(output.success),
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::TimedOut),
    }
}

#[test]
fn c37_timeout_applies_after_the_child_closes_its_streams() {
    let scratch = Scratch::new();
    let pids = scratch.text("mute.pid");
    let script = "echo $$ > \"$1\"; exec \"$2\" 297 </dev/null >&- 2>&-";
    let args = shell(script, &["mute", &pids, &real_sleep()]);
    let start = Instant::now();
    let result = deadline_run(args, Duration::from_secs(3));
    assert!(start.elapsed() < PATIENCE, "late: {:?}", start.elapsed());
    assert_eq!(
        result.expect_err("must time out").kind(),
        io::ErrorKind::TimedOut
    );
    let recorded = read_pids(Path::new(&pids));
    assert_eq!(recorded.len(), 1, "child did not start: {recorded:?}");
    assert!(stat_fields(recorded[0]).is_none(), "child was not reaped");
}

fn large_streams(script: &str) {
    let output = deadline_run(shell(script, &[]), LONG).unwrap();
    assert!(output.success);
    assert_eq!(output.stdout.len(), 2_000_000);
    assert_eq!(output.stderr.len(), 2_000_000);
    assert!(output.stdout.bytes().all(|byte| byte == b'o'));
    assert!(output.stderr.bytes().all(|byte| byte == b'e'));
}

#[test]
fn c37_large_stdout_then_stderr_does_not_stall() {
    large_streams(
        "head -c 2000000 /dev/zero | tr '\\0' o; head -c 2000000 /dev/zero | tr '\\0' e >&2",
    );
}

#[test]
fn c37_large_stderr_then_stdout_does_not_stall() {
    large_streams(
        "head -c 2000000 /dev/zero | tr '\\0' e >&2; head -c 2000000 /dev/zero | tr '\\0' o",
    );
}

struct Switch {
    child: Child,
}

impl Switch {
    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let mut status = None;
        eventually(limit, || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        status
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn signal(&self, signal: i32) {
        let sent = unsafe { libc::kill(self.child.id() as i32, signal) };
        assert_eq!(sent, 0, "signal was not delivered");
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_switch(
    script: &'static str,
    ttl: u64,
    state: &Path,
    command: &[String],
    path_prefix: Option<&Path>,
) -> Switch {
    let mut shell = switch_command(script, ttl, ttl, state, command);
    if let Some(prefix) = path_prefix {
        let path = std::env::var("PATH").unwrap_or_default();
        shell.env("PATH", format!("{}:{path}", prefix.display()));
    }
    spawn_switch(shell)
}

fn switch_command(
    script: &'static str,
    ttl: u64,
    grace: u64,
    state: &Path,
    command: &[String],
) -> Command {
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(script)
        .arg("nanna-deadman")
        .arg(ttl.to_string())
        .arg(state)
        .arg(grace.to_string())
        .args(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    shell
}

fn spawn_switch(mut shell: Command) -> Switch {
    static DEFAULT_SIGNALS: std::sync::Once = std::sync::Once::new();
    DEFAULT_SIGNALS.call_once(|| unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
    });
    Switch {
        child: shell.spawn().expect("sh starts"),
    }
}

fn script_of_switch() -> &'static str {
    within(deadman_script)
}

fn script_of_heartbeat() -> &'static str {
    within(heartbeat_script)
}

fn sleeper(scratch: &Scratch, prelude: &str) -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!("{prelude}echo $$ > \"$0\"; exec \"$1\" {NAP}"),
        scratch.text("command.pid"),
        real_sleep(),
    ]
}

fn command_pid(scratch: &Scratch) -> i32 {
    let path = scratch.path("command.pid");
    assert!(
        eventually(PATIENCE, || !read_pids(&path).is_empty()),
        "the switch never started the command"
    );
    read_pids(&path)[0]
}

fn state_dir(scratch: &Scratch) -> PathBuf {
    let dir = scratch.path("state");
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn beat(script: &'static str, state: &Path) -> (bool, String) {
    let scratch = Scratch::new();
    let out = scratch.path("stdout");
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("nanna-heartbeat")
        .arg(state)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out).unwrap())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("sh starts");
    let mut status = None;
    eventually(PATIENCE, || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the heartbeat script did not finish");
    }
    let stdout = fs::read_to_string(&out).unwrap();
    (status.unwrap().success(), stdout.trim().to_string())
}

#[test]
fn c38_heartbeat_writes_the_beat_and_prints_alive() {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    for _ in 0..2 {
        assert_eq!(beat(script, &state), (true, "alive".to_string()));
        assert!(state.join("beat").is_file());
        assert!(!state.join("expired").exists());
    }
}

#[test]
fn c38_heartbeat_after_the_marker_prints_expired() {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    fs::write(state.join("expired"), "").unwrap();
    assert_eq!(beat(script, &state), (true, "expired".to_string()));
    assert!(state.join("beat").is_file(), "the beat is written first");
    assert!(state.join("expired").exists(), "the marker is not touched");
}

#[test]
fn c38_heartbeat_that_cannot_write_never_prints_alive() {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let (success, stdout) = beat(script, &scratch.path("no-such-state"));
    assert_ne!(stdout, "alive", "success={success}");
}

#[test]
fn c38_silence_expires_with_status_124() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let start = Instant::now();
    let mut switch = start_switch(script, 3, &state, &sleeper(&scratch, ""), None);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(start.elapsed() >= Duration::from_secs(3), "expired early");
    assert!(state.join("expired").exists());
    let pid = command_pid(&scratch);
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
}

#[test]
fn c38_heartbeat_reports_expiry_after_the_switch_fired() {
    let switch_script = script_of_switch();
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(switch_script, 1, &state, &sleeper(&scratch, ""), None);
    assert!(switch.exit_within(PATIENCE).is_some());
    assert_eq!(beat(beat_script, &state), (true, "expired".to_string()));
}

#[test]
fn c38_expiry_kills_a_command_that_ignores_term() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = sleeper(&scratch, "trap '' TERM INT HUP; ");
    let mut switch = start_switch(script, 3, &state, &command, None);
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
}

#[test]
fn c38_beats_keep_it_alive_and_silence_then_expires_it() {
    let switch_script = script_of_switch();
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(switch_script, 12, &state, &sleeper(&scratch, ""), None);
    let pid = command_pid(&scratch);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(27) {
        assert_eq!(beat(beat_script, &state), (true, "alive".to_string()));
        assert!(switch.running(), "expired while beaten");
        thread::sleep(Duration::from_millis(300));
    }
    assert!(!gone_or_zombie(pid));
    assert!(!state.join("expired").exists());
    let status = switch.exit_within(PATIENCE).expect("silence expires it");
    assert_eq!(status.code(), Some(124));
}

#[test]
fn c38_the_switch_consumes_the_beat_file() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(script, 600, &state, &sleeper(&scratch, ""), None);
    command_pid(&scratch);
    for _ in 0..2 {
        fs::write(state.join("beat"), "").unwrap();
        assert!(
            eventually(PATIENCE, || !state.join("beat").exists()),
            "beat was not deleted"
        );
    }
    assert!(switch.running());
}

fn write_executable(path: &Path, body: &str) {
    let written = Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"")
        .arg("write")
        .arg(body)
        .arg(path)
        .status()
        .unwrap();
    assert!(written.success());
}

fn fake_sleep(scratch: &Scratch, state: &Path, beat_at: u32) -> PathBuf {
    let bin = scratch.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\n\
         if [ -e '{state}/expired' ]; then echo \"$*\" >> '{log}/after'; exec '{sleep}' 0.02; fi\n\
         echo \"$*\" >> '{log}/ticks'\n\
         n=$(wc -l < '{log}/ticks')\n\
         if [ \"$n\" -eq {beat_at} ]; then : > '{state}/beat'; fi\n\
         if [ \"$n\" -gt 200 ]; then exec '{sleep}' 1; fi\n\
         exec '{sleep}' 0.02\n",
        state = state.display(),
        log = scratch.dir.path().display(),
        sleep = real_sleep(),
    );
    write_executable(&bin.join("sleep"), &body);
    bin
}

fn ticks_until_expiry(ttl: u64, beat_at: u32) -> Vec<String> {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = fake_sleep(&scratch, &state, beat_at);
    let command = sleeper(&scratch, "");
    let mut switch = start_switch(script, ttl, &state, &command, Some(&bin));
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(state.join("expired").exists());
    fs::read_to_string(scratch.path("ticks"))
        .expect("the switch counts calls to sleep")
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn c38_expiry_counts_one_second_sleeps() {
    let ticks = ticks_until_expiry(5, 0);
    assert!((5..=6).contains(&ticks.len()), "{} ticks", ticks.len());
    assert!(ticks.iter().all(|arg| arg == "1"), "{ticks:?}");
}

#[test]
fn c38_a_beat_resets_the_count() {
    let ticks = ticks_until_expiry(5, 4);
    assert!((9..=11).contains(&ticks.len()), "{} ticks", ticks.len());
}

#[test]
fn c38_a_beat_in_the_last_tick_still_resets_the_count() {
    let ticks = ticks_until_expiry(5, 5);
    assert!((10..=12).contains(&ticks.len()), "{} ticks", ticks.len());
}

#[test]
fn c38_expiry_exits_within_one_tick_of_the_limit() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = fake_sleep(&scratch, &state, 0);
    let command = sleeper(&scratch, "trap '' TERM INT HUP; ");
    let mut switch = start_switch(script, 150, &state, &command, Some(&bin));
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    let after: f64 = fs::read_to_string(scratch.path("after"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse::<f64>().expect("a sleep duration"))
        .sum();
    assert!(after <= 1.000_001, "slept {after} s past the limit");
}

#[test]
fn c38_expiry_status_wins_and_the_marker_precedes_any_signal() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let seen = scratch.path("seen");
    let command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "trap 'if [ -e \"$2/expired\" ]; then echo marked > \"$3\"; else echo unmarked > \"$3\"; fi; exit 0' TERM; \"$1\" 297 & echo $! > \"$4\"; echo $$ > \"$0\"; wait"
            .to_string(),
        scratch.text("command.pid"),
        real_sleep(),
        state.display().to_string(),
        seen.display().to_string(),
        scratch.text("nap.pid"),
    ];
    let mut switch = start_switch(script, 3, &state, &command, None);
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    let observed = fs::read_to_string(&seen).unwrap_or_default();
    assert_ne!(observed.trim(), "unmarked", "signalled before the marker");
}

fn minimal_path(scratch: &Scratch) -> PathBuf {
    let bin = scratch.path("minimal");
    fs::create_dir_all(&bin).unwrap();
    for tool in ["sleep", "rm"] {
        let real = which::which(tool).expect("tool is installed");
        std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
    }
    bin
}

fn beat_with_path(script: &'static str, state: &Path, path: &Path) -> String {
    let scratch = Scratch::new();
    let out = scratch.path("stdout");
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("nanna-heartbeat")
        .arg(state)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .expect("sh starts");
    let status = Reaped(child).finish(PATIENCE).expect("heartbeat ends");
    assert!(status.success());
    fs::read_to_string(&out).unwrap().trim().to_string()
}

#[test]
fn c38_scripts_need_only_sh_sleep_and_rm() {
    let switch_script = script_of_switch();
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = minimal_path(&scratch);
    assert_eq!(beat_with_path(beat_script, &state, &bin), "alive");
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(switch_script)
        .arg("nanna-deadman")
        .arg("2")
        .arg(&state)
        .arg("2")
        .args(sleeper(&scratch, ""))
        .env("PATH", &bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let start = Instant::now();
    let mut switch = Switch {
        child: shell.spawn().expect("sh starts"),
    };
    let pid = command_pid(&scratch);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(start.elapsed() >= Duration::from_secs(2), "expired early");
    assert!(!state.join("beat").exists(), "beat was not consumed");
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    assert_eq!(beat_with_path(beat_script, &state, &bin), "expired");
}

#[test]
fn c38_a_command_killed_by_a_signal_keeps_its_shell_status() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = strings(&["/bin/sh", "-c", "kill -KILL $$"]);
    let mut switch = start_switch(script, 600, &state, &command, None);
    let status = switch.exit_within(PATIENCE).expect("exits with command");
    assert!(
        status.code() == Some(128 + libc::SIGKILL)
            || std::os::unix::process::ExitStatusExt::signal(&status) == Some(libc::SIGKILL),
        "{status:?}"
    );
    assert!(!state.join("expired").exists());
}

#[test]
fn c38_exits_with_the_command_status() {
    let script = script_of_switch();
    for code in [0, 1, 7, 124, 200] {
        let scratch = Scratch::new();
        let state = state_dir(&scratch);
        let command = strings(&["/bin/sh", "-c", &format!("exit {code}")]);
        let mut switch = start_switch(script, 600, &state, &command, None);
        let status = switch.exit_within(PATIENCE).expect("exits with command");
        assert_eq!(status.code(), Some(code));
        assert!(!state.join("expired").exists());
    }
}

#[test]
fn c38_exit_status_of_a_command_that_runs_a_while() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = strings(&["/bin/sh", "-c", "\"$0\" 2; exit 9", &real_sleep()]);
    let mut switch = start_switch(script, 600, &state, &command, None);
    let status = switch.exit_within(PATIENCE).expect("exits with command");
    assert_eq!(status.code(), Some(9));
}

#[test]
fn c38_missing_command_reports_a_failure_status() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = vec![scratch.text("no-such-server")];
    let mut switch = start_switch(script, 600, &state, &command, None);
    let status = switch.exit_within(PATIENCE).expect("exits");
    assert!(
        status.code().is_some_and(|code| code != 0 && code != 124),
        "{status:?}"
    );
    assert!(!state.join("expired").exists());
}

#[test]
fn c38_command_arguments_are_passed_verbatim() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let out = scratch.text("argv");
    let command = strings(&[
        "/bin/sh",
        "-c",
        "printf '<%s>' \"$@\" > \"$0\"",
        &out,
        "a b",
        "",
        "*",
        "--flag",
        "$HOME",
        "q\"uote",
    ]);
    let mut switch = start_switch(script, 600, &state, &command, None);
    assert!(switch.exit_within(PATIENCE).is_some());
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        "<a b><><*><--flag><$HOME><q\"uote>"
    );
}

fn signal_stops_the_command(signal: i32) {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(script, 600, &state, &sleeper(&scratch, ""), None);
    let pid = command_pid(&scratch);
    fs::write(state.join("beat"), "").unwrap();
    assert!(eventually(PATIENCE, || !state.join("beat").exists()));
    switch.signal(signal);
    assert!(switch.exit_within(PATIENCE).is_some(), "switch ignored it");
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
}

#[test]
fn c38_term_stops_the_command_and_exits() {
    signal_stops_the_command(libc::SIGTERM);
}

#[test]
fn c38_int_stops_the_command_and_exits() {
    signal_stops_the_command(libc::SIGINT);
}

fn beat_in_background(
    script: &'static str,
    state: &Path,
    out: &Path,
    path: Option<&Path>,
) -> Reaped {
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(script)
        .arg("nanna-heartbeat")
        .arg(state)
        .stdin(Stdio::null())
        .stdout(fs::File::create(out).unwrap())
        .stderr(Stdio::null());
    if let Some(path) = path {
        shell.env("PATH", path);
    }
    Reaped(shell.spawn().expect("sh starts"))
}

fn heartbeat_waits_for_the_verdict(
    tools: Option<&[&str]>,
    verdict: impl Fn(&Path),
    expected: &str,
) {
    let script = script_of_heartbeat();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    fs::write(state.join("expiring"), "").unwrap();
    let out = scratch.path("stdout");
    let path = tools.map(|tools| tool_directory(&scratch, "restricted", tools));
    let mut child = beat_in_background(script, &state, &out, path.as_deref());
    assert!(eventually(PATIENCE, || state.join("beat").exists()));
    thread::sleep(Duration::from_millis(1500));
    assert!(child.0.try_wait().unwrap().is_none(), "answered too early");
    assert_eq!(fs::read_to_string(&out).unwrap(), "");
    verdict(&state);
    let status = child.finish(PATIENCE).expect("heartbeat ends");
    assert!(status.success());
    assert_eq!(fs::read_to_string(&out).unwrap().trim(), expected);
}

fn retract(state: &Path) {
    fs::remove_file(state.join("expiring")).unwrap();
}

#[test]
fn c38_heartbeat_waits_while_expiring_and_reports_a_retraction() {
    heartbeat_waits_for_the_verdict(None, retract, "alive");
}

#[test]
fn c38_heartbeat_waits_while_expiring_and_reports_an_expiry() {
    heartbeat_waits_for_the_verdict(
        None,
        |state| fs::write(state.join("expired"), "").unwrap(),
        "expired",
    );
}

fn standard_directories_hold(tools: &[&str]) -> bool {
    tools.iter().all(|tool| {
        ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
            .iter()
            .any(|directory| Path::new(directory).join(tool).exists())
    })
}

#[test]
fn c38_a_heartbeat_with_a_bare_path_can_still_wait() {
    if !standard_directories_hold(&["sleep"]) {
        return;
    }
    heartbeat_waits_for_the_verdict(Some(&[]), retract, "alive");
}

fn make_fifo(path: &Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

fn drain_fifo(path: &Path) {
    let path = path.to_path_buf();
    within(move || {
        fs::read(path).unwrap();
    });
}

fn switch_blocked_at_the_limit(marker: &str, scratch: &Scratch) -> (Switch, PathBuf) {
    let script = script_of_switch();
    let state = state_dir(scratch);
    make_fifo(&state.join(marker));
    let bin = scratch.path("bin");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\n\
         echo \"$*\" >> '{log}/ticks'\n\
         if [ \"$(wc -l < '{log}/ticks')\" -gt 3 ]; then exec '{sleep}' 5; fi\n\
         exec '{sleep}' 0.02\n",
        log = scratch.dir.path().display(),
        sleep = real_sleep(),
    );
    write_executable(&bin.join("sleep"), &body);
    let command = sleeper(scratch, "");
    let switch = start_switch(script, 3, &state, &command, Some(&bin));
    command_pid(scratch);
    let ticks = scratch.path("ticks");
    assert!(
        eventually(PATIENCE, || fs::read_to_string(&ticks)
            .is_ok_and(|text| text.lines().count() >= 3)),
        "the switch never reached its limit"
    );
    thread::sleep(Duration::from_millis(500));
    (switch, state)
}

#[test]
fn c38_a_heartbeat_told_expired_is_never_followed_by_a_surviving_switch() {
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let (mut switch, state) = switch_blocked_at_the_limit("expired", &scratch);
    assert_eq!(beat(beat_script, &state), (true, "expired".to_string()));
    drain_fifo(&state.join("expired"));
    let status = switch
        .exit_within(PATIENCE)
        .expect("a switch that was reported expired must stop");
    assert_eq!(status.code(), Some(124));
    assert!(
        std::os::unix::fs::FileTypeExt::is_fifo(
            &fs::symlink_metadata(state.join("expired"))
                .expect("a reported expiry is never retracted")
                .file_type()
        ),
        "the switch retracted a reported expiry and expired a second time"
    );
}

#[test]
fn c38_a_beat_during_the_tentative_marker_keeps_the_container_and_says_alive() {
    let beat_script = script_of_heartbeat();
    let scratch = Scratch::new();
    let (mut switch, state) = switch_blocked_at_the_limit("expiring", &scratch);
    let out = scratch.path("stdout");
    let mut child = beat_in_background(beat_script, &state, &out, None);
    assert!(eventually(PATIENCE, || state.join("beat").exists()));
    thread::sleep(Duration::from_millis(500));
    assert!(child.0.try_wait().unwrap().is_none(), "answered too early");
    drain_fifo(&state.join("expiring"));
    let status = child.finish(PATIENCE).expect("heartbeat ends");
    assert!(status.success());
    assert_eq!(fs::read_to_string(&out).unwrap().trim(), "alive");
    assert!(!state.join("expired").exists());
    assert!(switch.running());
}

#[test]
fn c38_expiry_passes_through_the_tentative_marker() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let mut switch = start_switch(script, 1, &state, &sleeper(&scratch, ""), None);
    assert!(switch.exit_within(PATIENCE).is_some());
    assert!(state.join("expiring").exists());
    assert!(state.join("expired").exists());
}

fn tool_directory(scratch: &Scratch, name: &str, tools: &[&str]) -> PathBuf {
    let bin = scratch.path(name);
    fs::create_dir_all(&bin).unwrap();
    for tool in tools {
        let real = which::which(tool).expect("tool is installed");
        std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
    }
    bin
}

fn expires_with_server_path(tools: &[&str]) {
    if !standard_directories_hold(&["sleep", "rm"]) {
        return;
    }
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = tool_directory(&scratch, "restricted", tools);
    fs::write(state.join("beat"), "").unwrap();
    let mut shell = switch_command(script, 2, 1, &state, &sleeper(&scratch, ""));
    shell.env("PATH", &bin);
    let start = Instant::now();
    let mut switch = spawn_switch(shell);
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(start.elapsed() >= Duration::from_secs(2), "expired early");
    assert!(!state.join("beat").exists(), "beat was not consumed");
}

#[test]
fn c38_a_server_path_without_rm_does_not_disable_the_switch() {
    expires_with_server_path(&["sleep"]);
}

#[test]
fn c38_a_server_path_without_any_tool_does_not_disable_the_switch() {
    expires_with_server_path(&[]);
}

#[test]
fn c38_the_server_sees_its_environment_unchanged() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let out = scratch.text("environment");
    let names = [
        "ttl", "state", "grace", "child", "idle", "waited", "tick", "PATH",
    ];
    let command = strings(&[
        "/bin/sh",
        "-c",
        "printf '<%s>' \"$ttl\" \"$state\" \"$grace\" \"$child\" \"$idle\" \"$waited\" \"$tick\" \"$PATH\" > \"$0\"",
        &out,
    ]);
    let mut shell = switch_command(script, 600, 1, &state, &command);
    let sleep = PathBuf::from(real_sleep());
    let tools = sleep.parent().expect("sleep has a directory").display();
    let value = |name: &str| match name {
        "PATH" => format!("/server/PATH:{tools}"),
        _ => format!("/server/{name}"),
    };
    for name in names {
        shell.env(name, value(name));
    }
    let mut switch = spawn_switch(shell);
    assert!(switch.exit_within(PATIENCE).is_some());
    let expected: String = names
        .iter()
        .map(|name| format!("<{}>", value(name)))
        .collect();
    assert_eq!(fs::read_to_string(&out).unwrap(), expected);
}

fn failing_tool(scratch: &Scratch, tool: &str) -> PathBuf {
    let bin = scratch.path("failing");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\necho x >> '{}/calls'\nexit 1\n",
        scratch.dir.path().display()
    );
    write_executable(&bin.join(tool), &body);
    bin
}

#[test]
fn c38_a_beat_that_cannot_be_consumed_does_not_keep_the_container() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = failing_tool(&scratch, "rm");
    fs::write(state.join("beat"), "").unwrap();
    let mut switch = start_switch(script, 2, &state, &sleeper(&scratch, ""), Some(&bin));
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(state.join("expired").exists());
}

#[test]
fn c38_a_failing_sleep_expires_at_once() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = failing_tool(&scratch, "sleep");
    let mut switch = start_switch(script, 600, &state, &sleeper(&scratch, ""), Some(&bin));
    let status = switch.exit_within(PATIENCE).expect("the switch expires");
    assert_eq!(status.code(), Some(124));
    assert!(state.join("expired").exists());
    let calls = fs::read_to_string(scratch.path("calls")).unwrap();
    assert!(
        calls.lines().count() <= 2,
        "{} calls",
        calls.lines().count()
    );
}

fn stop_by_signal(ttl: u64, grace: u64, signal: i32) -> (Option<i32>, Duration) {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let command = sleeper(&scratch, "trap '' TERM INT; ");
    let mut switch = spawn_switch(switch_command(script, ttl, grace, &state, &command));
    let pid = command_pid(&scratch);
    let real = real_sleep();
    assert!(eventually(PATIENCE, || fs::read(format!(
        "/proc/{pid}/cmdline"
    ))
    .is_ok_and(|line| line.starts_with(real.as_bytes()))));
    fs::write(state.join("beat"), "").unwrap();
    assert!(eventually(PATIENCE, || !state.join("beat").exists()));
    let start = Instant::now();
    switch.signal(signal);
    let status = switch.exit_within(PATIENCE).expect("switch ignored it");
    let took = start.elapsed();
    assert!(
        eventually(PATIENCE, || gone_or_zombie(pid)),
        "command alive"
    );
    (status.code(), took)
}

#[test]
fn c38_a_command_that_ignores_term_is_killed_after_the_grace() {
    for (signal, code) in [(libc::SIGTERM, 143), (libc::SIGINT, 130)] {
        let (status, took) = stop_by_signal(600, 2, signal);
        assert_eq!(status, Some(code));
        assert!(took >= Duration::from_secs(2), "killed early: {took:?}");
    }
}

#[test]
fn c38_a_grace_longer_than_the_ttl_is_honoured_in_full() {
    let (status, took) = stop_by_signal(3, 7, libc::SIGTERM);
    assert_eq!(status, Some(143));
    assert!(took >= Duration::from_secs(7), "killed early: {took:?}");
}

#[test]
fn c38_term_is_forwarded_without_waiting_for_the_tick() {
    let script = script_of_switch();
    let scratch = Scratch::new();
    let state = state_dir(&scratch);
    let bin = scratch.path("slow");
    fs::create_dir_all(&bin).unwrap();
    let body = format!(
        "#!/bin/sh\n\
         if mkdir '{dir}/first' 2>/dev/null; then exec '{sleep}' 30; fi\n\
         exec '{sleep}' 0.05\n",
        dir = scratch.dir.path().display(),
        sleep = real_sleep(),
    );
    write_executable(&bin.join("sleep"), &body);
    let command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "trap ': > \"$3\"; exit 0' TERM; \"$1\" 297 & echo $! > \"$2\"; echo $$ > \"$0\"; wait"
            .to_string(),
        scratch.text("command.pid"),
        real_sleep(),
        scratch.text("nap.pid"),
        scratch.text("termed"),
    ];
    let mut switch = start_switch(script, 600, &state, &command, Some(&bin));
    command_pid(&scratch);
    assert!(eventually(PATIENCE, || scratch.path("first").exists()));
    let start = Instant::now();
    switch.signal(libc::SIGTERM);
    assert!(eventually(PATIENCE, || scratch.path("termed").exists()));
    let took = start.elapsed();
    assert!(took < Duration::from_secs(15), "forwarded after {took:?}");
    assert!(switch.exit_within(PATIENCE).is_some());
}

#[derive(Debug, Clone)]
struct Request {
    method: String,
    target: String,
    body: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Answer {
    Status(u16),
    Late(u16, Duration),
    Silence,
    Close,
    Stall(u16),
}

struct Server {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn start(tags: Answer, show: Answer) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, count, halt) = (requests.clone(), connections.clone(), stop.clone());
        thread::spawn(move || {
            while !halt.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        count.fetch_add(1, Ordering::SeqCst);
                        let (seen, halt) = (seen.clone(), halt.clone());
                        thread::spawn(move || serve(stream, tags, show, &seen, &halt));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            addr,
            requests,
            connections,
            stop,
        }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn parse_request(buffer: &[u8]) -> Option<Request> {
    let end = buffer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let body = buffer.get(end + 4..end + 4 + length)?.to_vec();
    Some(Request {
        method,
        target,
        body,
    })
}

fn serve(
    mut stream: TcpStream,
    tags: Answer,
    show: Answer,
    seen: &Mutex<Vec<Request>>,
    halt: &AtomicBool,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let start = Instant::now();
    let mut buffer = Vec::new();
    let request = loop {
        if halt.load(Ordering::SeqCst) || start.elapsed() > HANG_LIMIT {
            return;
        }
        if let Some(request) = parse_request(&buffer) {
            break request;
        }
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
    };
    let answer = if request.target.ends_with("/api/tags") {
        tags
    } else if request.target.ends_with("/api/show") {
        show
    } else {
        Answer::Status(418)
    };
    seen.lock().unwrap().push(request);
    let status = match answer {
        Answer::Status(status) => status,
        Answer::Late(status, delay) => {
            thread::sleep(delay);
            status
        }
        Answer::Silence => {
            while !halt.load(Ordering::SeqCst) && start.elapsed() < HANG_LIMIT {
                thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        Answer::Close => return,
        Answer::Stall(status) => {
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n"
            );
            let _ = stream.flush();
            while !halt.load(Ordering::SeqCst) && start.elapsed() < HANG_LIMIT {
                thread::sleep(Duration::from_millis(20));
            }
            return;
        }
    };
    let body = r#"{"models":[]}"#;
    let length = if status == 204 || status == 304 {
        0
    } else {
        body.len()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{}",
        &body[..length]
    );
    let _ = stream.flush();
}

const MODEL: &str = "sample-model:q4";

fn probe_once(endpoint: SocketAddr, request_timeout: Duration) -> Readiness {
    within(move || {
        let probe = OllamaProbe::new(request_timeout);
        let key = ModelKey::parse(MODEL).expect("valid model");
        probe.probe(endpoint, &key)
    })
}

fn is_not_ready(readiness: &Readiness) -> bool {
    matches!(readiness, Readiness::NotReady(_))
}

#[test]
fn c39_both_ok_is_ready() {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    assert_eq!(probe_once(server.addr, LONG), Readiness::Ready);
}

#[test]
fn c39_calls_tags_then_show_with_the_model_key() {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    probe_once(server.addr, LONG);
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(
        (requests[0].method.as_str(), requests[0].target.as_str()),
        ("GET", "/api/tags")
    );
    assert_eq!(
        (requests[1].method.as_str(), requests[1].target.as_str()),
        ("POST", "/api/show")
    );
    let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body, serde_json::json!({ "model": MODEL }));
}

#[test]
fn c39_sends_the_canonical_key() {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    let endpoint = server.addr;
    within(move || {
        let probe = OllamaProbe::new(LONG);
        let key = ModelKey::parse("registry.ollama.ai/library/Sample").expect("valid model");
        probe.probe(endpoint, &key)
    });
    let requests = server.requests();
    let body: serde_json::Value =
        serde_json::from_slice(&requests.last().expect("show was called").body).unwrap();
    assert_eq!(body, serde_json::json!({ "model": "sample:latest" }));
}

#[test]
fn c39_show_not_found_is_model_missing() {
    let server = Server::start(Answer::Status(200), Answer::Status(404));
    assert_eq!(probe_once(server.addr, LONG), Readiness::ModelMissing);
}

#[test]
fn c39_every_other_status_pair_is_not_ready() {
    for (tags, show) in [
        (404, 200),
        (404, 404),
        (500, 200),
        (503, 404),
        (201, 200),
        (204, 200),
        (200, 201),
        (200, 204),
        (200, 400),
        (200, 401),
        (200, 500),
        (200, 503),
        (302, 200),
        (200, 302),
    ] {
        let server = Server::start(Answer::Status(tags), Answer::Status(show));
        let readiness = probe_once(server.addr, LONG);
        assert!(is_not_ready(&readiness), "{tags}/{show}: {readiness:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn c39_readiness_follows_the_two_statuses(
        tags in prop_oneof![Just(200u16), 200u16..600],
        show in prop_oneof![Just(200u16), Just(404u16), 200u16..600],
    ) {
        let server = Server::start(Answer::Status(tags), Answer::Status(show));
        let readiness = probe_once(server.addr, LONG);
        match (tags, show) {
            (200, 200) => prop_assert_eq!(readiness, Readiness::Ready),
            (200, 404) => prop_assert_eq!(readiness, Readiness::ModelMissing),
            _ => prop_assert!(is_not_ready(&readiness), "{tags}/{show}: {readiness:?}"),
        }
    }
}

#[test]
fn c39_refused_connection_is_not_ready() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let endpoint = listener.local_addr().unwrap();
    drop(listener);
    let readiness = probe_once(endpoint, LONG);
    assert!(is_not_ready(&readiness), "{readiness:?}");
}

fn silent_request_is_bounded(tags: Answer, show: Answer) {
    let server = Server::start(tags, show);
    let endpoint = server.addr;
    let start = Instant::now();
    let readiness = probe_once(endpoint, Duration::from_secs(1));
    assert!(is_not_ready(&readiness), "{readiness:?}");
    assert!(start.elapsed() < PATIENCE, "unbounded request");
}

#[test]
fn c39_silent_tags_request_is_bounded() {
    silent_request_is_bounded(Answer::Silence, Answer::Status(200));
}

#[test]
fn c39_silent_show_request_is_bounded() {
    silent_request_is_bounded(Answer::Status(200), Answer::Silence);
}

#[test]
fn c39_the_bound_applies_to_each_request_separately() {
    let delay = Duration::from_secs(4);
    let server = Server::start(Answer::Late(200, delay), Answer::Late(200, delay));
    assert_eq!(
        probe_once(server.addr, Duration::from_secs(7)),
        Readiness::Ready
    );
}

#[test]
fn c39_the_configured_timeout_is_the_bound() {
    let late = Answer::Late(200, Duration::from_secs(8));
    for (tags, show) in [(late, Answer::Status(200)), (Answer::Status(200), late)] {
        let server = Server::start(tags, show);
        let readiness = probe_once(server.addr, Duration::from_secs(1));
        assert!(is_not_ready(&readiness), "{readiness:?}");
    }
}

#[test]
fn c39_a_dropped_connection_is_not_ready() {
    for (tags, show) in [
        (Answer::Close, Answer::Status(200)),
        (Answer::Status(200), Answer::Close),
    ] {
        let server = Server::start(tags, show);
        let readiness = probe_once(server.addr, LONG);
        assert!(is_not_ready(&readiness), "{readiness:?}");
    }
}

#[test]
fn c39_a_stalled_response_body_is_bounded() {
    for (tags, show) in [
        (Answer::Stall(200), Answer::Status(200)),
        (Answer::Status(200), Answer::Stall(200)),
    ] {
        let server = Server::start(tags, show);
        let start = Instant::now();
        let readiness = probe_once(server.addr, Duration::from_secs(1));
        assert_ne!(readiness, Readiness::ModelMissing);
        assert!(start.elapsed() < PATIENCE, "unbounded body read");
    }
}

#[test]
fn c39_one_probe_asks_the_server_every_time() {
    let healthy = Server::start(Answer::Status(200), Answer::Status(200));
    let missing = Server::start(Answer::Status(200), Answer::Status(404));
    let (first, second) = (healthy.addr, missing.addr);
    let answers = within(move || {
        let probe = OllamaProbe::new(LONG);
        let key = ModelKey::parse(MODEL).expect("valid model");
        [first, second, first].map(|endpoint| probe.probe(endpoint, &key))
    });
    assert_eq!(
        answers,
        [Readiness::Ready, Readiness::ModelMissing, Readiness::Ready]
    );
    assert_eq!(healthy.requests().len(), 4);
    assert_eq!(missing.requests().len(), 2);
}

fn discard<T>(_value: T) {}

fn probe_on_runtime(mut builder: tokio::runtime::Builder) {
    let server = Server::start(Answer::Status(200), Answer::Status(200));
    let endpoint = server.addr;
    let readiness = within(move || {
        let runtime = builder.enable_all().build().unwrap();
        runtime.block_on(async move {
            discard(OllamaProbe::new(LONG));
            let probe = OllamaProbe::new(LONG);
            let key = ModelKey::parse(MODEL).expect("valid model");
            let readiness = probe.probe(endpoint, &key);
            let copy = probe.clone();
            discard(probe);
            discard(copy);
            readiness
        })
    });
    assert_eq!(readiness, Readiness::Ready);
}

#[test]
fn c39_usable_on_a_current_thread_runtime() {
    probe_on_runtime(tokio::runtime::Builder::new_current_thread());
}

#[test]
fn c39_usable_on_a_multi_thread_runtime() {
    probe_on_runtime(tokio::runtime::Builder::new_multi_thread());
}

struct Reaped(Child);

impl Reaped {
    fn finish(&mut self, limit: Duration) -> Option<ExitStatus> {
        let mut status = None;
        eventually(limit, || {
            status = self.0.try_wait().unwrap();
            status.is_some()
        });
        status
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const PROXY_TARGET: &str = "NANNA_C39_TARGET";

#[test]
fn c39_probe_ignores_proxy_variables() {
    if let Ok(target) = std::env::var(PROXY_TARGET) {
        let endpoint: SocketAddr = target.parse().unwrap();
        assert_eq!(probe_once(endpoint, LONG), Readiness::Ready);
        return;
    }
    let target = Server::start(Answer::Status(200), Answer::Status(200));
    let proxy = Server::start(Answer::Status(502), Answer::Status(502));
    let proxy_url = format!("http://{}", proxy.addr);
    let scratch = Scratch::new();
    let log = scratch.path("child.log");
    let sink = fs::File::create(&log).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "c39_probe_ignores_proxy_variables",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROXY_TARGET, target.addr.to_string())
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("REQUEST_METHOD")
        .stdin(Stdio::null())
        .stdout(sink.try_clone().unwrap())
        .stderr(sink);
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        command.env(name, &proxy_url);
    }
    let mut child = Reaped(command.spawn().unwrap());
    let status = child.finish(HANG_LIMIT + PATIENCE);
    let output = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        status.is_some_and(|status| status.success()),
        "probe under proxy variables failed:\n{output}"
    );
    assert!(output.contains("1 passed"), "{output}");
    assert_eq!(proxy.connections.load(Ordering::SeqCst), 0, "proxy used");
    assert_eq!(target.requests().len(), 2);
}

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
