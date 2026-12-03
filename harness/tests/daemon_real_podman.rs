#![cfg(unix)]

use harness::daemon::config::Timeouts;
use harness::daemon::ensure::{ensure, Ensured, Env, Systemd};
use harness::daemon::manage;
use harness::daemon::podman::ContainerState;
use harness::daemon::proxy::{run_proxy, PodmanConnector, ProxyOptions};
use harness::daemon::volumes;
use harness::daemon::{DaemonConfig, Podman};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn enabled() -> bool {
    std::env::var("NANNA_REAL_PODMAN_TESTS").as_deref() == Ok("1")
}

struct Cleanup(Env);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let podman = self.0.podman.program().to_path_buf();
        let run = |args: &[&str]| {
            let _ = std::process::Command::new(&podman).args(args).output();
        };
        run(&["rm", "-f", &self.0.config.name]);
        run(&["volume", "rm", "-f", &self.0.config.state_volume]);
        run(&["volume", "rm", "-f", &self.0.config.config_volume]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_survives_a_crash_a_stop_and_a_disconnecting_client_on_real_podman() {
    if !enabled() {
        eprintln!("skipping: set NANNA_REAL_PODMAN_TESTS=1 to run against rootless podman");
        return;
    }
    let unique = format!(
        "nanna-rt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000
    );
    let mut config = DaemonConfig::from_lookup(&|_| None);
    config.name = format!("{unique}-daemon");
    config.pod = None;
    config.state_volume = format!("{unique}-state");
    config.config_volume = format!("{unique}-config");
    config.cargo_volume = format!("{unique}-cargo");
    config.repo_prefix = format!("{unique}-repo-");
    config.model = "qwen3:0.6b".into();
    if let Ok(image) = std::env::var("NANNA_REAL_PODMAN_IMAGE") {
        config.image = image;
    }
    let tmp = tempfile::tempdir().unwrap();
    let env = Env {
        podman: Podman::new(),
        systemd: Systemd::new("systemctl", tmp.path().join("units")),
        config,
        timeouts: Timeouts {
            start: Duration::from_secs(120),
            ready: Duration::from_secs(120),
            poll: Duration::from_millis(500),
        },
    };
    let _cleanup = Cleanup(env.clone());

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/identities/global");
    let report = volumes::install_catalog(&env, &fixtures).await.unwrap();
    assert!(report.contains("identities:"), "{report}");

    assert_eq!(ensure(&env).await.unwrap(), Ensured::Created);
    let inspect = env
        .podman
        .require(&["inspect", "--format", "{{json .HostConfig.PortBindings}}|{{.HostConfig.Privileged}}|{{.HostConfig.RestartPolicy.Name}}|{{json .HostConfig.SecurityOpt}}", &env.config.name])
        .await
        .unwrap();
    let parts: Vec<&str> = inspect.split('|').collect();
    assert!(parts[0] == "{}" || parts[0] == "null", "{inspect}");
    assert_eq!(parts[1], "false", "{inspect}");
    assert_eq!(parts[2], "on-failure", "{inspect}");
    let mounts = env
        .podman
        .require(&[
            "inspect",
            "--format",
            "{{range .Mounts}}{{.Type}} {{end}}",
            &env.config.name,
        ])
        .await
        .unwrap();
    assert!(mounts.split_whitespace().all(|t| t == "volume"), "{mounts}");

    let mut session = Session::start(&env);
    session.initialize().await;
    let tools = session.call("tools/list", json!({})).await;
    assert!(tools["result"]["tools"].as_array().unwrap().len() > 3);
    session.close().await;
    assert_eq!(
        env.podman.container_state(&env.config.name).await.unwrap(),
        ContainerState::Running
    );

    env.podman
        .capture(&["kill", &env.config.name])
        .await
        .unwrap();
    let again = ensure(&env).await.unwrap();
    assert!(
        matches!(again, Ensured::Started | Ensured::AlreadyRunning),
        "{again:?}"
    );

    manage::stop(&env).await.unwrap();
    assert_eq!(
        env.podman.container_state(&env.config.name).await.unwrap(),
        ContainerState::Absent
    );
    assert!(env
        .podman
        .volume_exists(&env.config.state_volume)
        .await
        .unwrap());
    assert_eq!(ensure(&env).await.unwrap(), Ensured::Created);
    let (report, running) = manage::status(&env).await.unwrap();
    assert!(running && report.contains("tasks: none"), "{report}");
}

struct Session {
    input: Option<tokio::io::DuplexStream>,
    lines: tokio::sync::mpsc::UnboundedReceiver<Value>,
    done: tokio::task::JoinHandle<Result<(), harness::daemon::proxy::ProxyError>>,
    next: u64,
}

impl Session {
    fn start(env: &Env) -> Self {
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
            client: "real".into(),
        });
        let done = tokio::spawn(run_proxy(
            connector,
            ProxyOptions::default(),
            proxy_in,
            proxy_out,
        ));
        Self {
            input: Some(input),
            lines,
            done,
            next: 1,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let line = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        );
        self.input
            .as_mut()
            .unwrap()
            .write_all(line.as_bytes())
            .await
            .unwrap();
        loop {
            let value = tokio::time::timeout(Duration::from_secs(180), self.lines.recv())
                .await
                .expect("no reply")
                .expect("closed");
            if value["id"] == id {
                return value;
            }
        }
    }

    async fn initialize(&mut self) {
        let reply = self
            .call("initialize", json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"real","version":"0"}}))
            .await;
        assert!(reply["result"]["protocolVersion"].is_string(), "{reply}");
    }

    async fn close(mut self) {
        self.input = None;
        let finished = tokio::time::timeout(Duration::from_secs(30), self.done).await;
        assert!(matches!(finished, Ok(Ok(Ok(())))), "{finished:?}");
    }
}
