#![cfg(unix)]

#[path = "model_lifecycle_support/podman.rs"]
mod podman;
#[path = "model_lifecycle_support/podman_scratch.rs"]
mod podman_scratch;
#[path = "model_lifecycle_support/podman_shell.rs"]
mod podman_shell;

use harness::model_lifecycle::{
    deadman_script, heartbeat_script, ContainerRecord, ContainerState, DeadlineRunner, Heartbeat,
    Launch, ModelRuntime, NamedVolume, PodmanRuntime, RuntimeError, TimedRunner, DOMAIN_LABEL,
    MANAGED_LABEL, MODEL_LABEL, SPEC_LABEL, STATE_DIR,
};
use harness::sidecar::RunOutput;
use podman::*;
use podman_scratch::*;
use podman_shell::*;
use proptest::prelude::*;
use proptest::test_runner::Config as ProptestConfig;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
