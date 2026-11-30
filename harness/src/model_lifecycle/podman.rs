use super::{
    deadman_script, heartbeat_script, ContainerRecord, ContainerState, Heartbeat, Launch,
    ModelRuntime, RuntimeError, DOMAIN_LABEL, STATE_DIR,
};
use crate::sidecar::RunOutput;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const PROGRAM: &str = "podman";
const SCOPE_PROGRAM: &str = "systemd-run";
const SCOPE_ARGS: [&str; 5] = ["--user", "--scope", "--collect", "--quiet", "--"];
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const LOOPBACK: &str = "127.0.0.1";

/// Runs one command with a deadline.
pub trait TimedRunner: Send + Sync {
    /// Runs `program args...`, failing with [`std::io::ErrorKind::TimedOut`] at the deadline.
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> std::io::Result<RunOutput>;
}

/// [`TimedRunner`] that runs the child in its own process group and kills it at the deadline.
///
/// ```
/// # #[cfg(unix)]
/// # fn main() -> std::io::Result<()> {
/// use harness::model_lifecycle::{DeadlineRunner, TimedRunner};
/// use std::time::Duration;
///
/// let args = ["-c".to_string(), "echo hello".to_string()];
/// let output = DeadlineRunner.run("/bin/sh", &args, Duration::from_secs(30))?;
/// assert_eq!(output.stdout, "hello\n");
/// # Ok(())
/// # }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct DeadlineRunner;

#[cfg(unix)]
impl TimedRunner for DeadlineRunner {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> std::io::Result<RunOutput> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let result = super::sys::collect(&mut child, timeout);
        if result.is_err() {
            super::sys::kill_and_reap(child);
        }
        result
    }
}

#[cfg(not(unix))]
impl TimedRunner for DeadlineRunner {
    fn run(
        &self,
        _program: &str,
        _args: &[String],
        _timeout: Duration,
    ) -> std::io::Result<RunOutput> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// [`ModelRuntime`] over the `podman` command line.
///
/// ```no_run
/// use harness::model_lifecycle::{ModelRuntime, PodmanRuntime};
///
/// let graph_root = PodmanRuntime::system().store_identity()?;
/// # Ok::<(), harness::model_lifecycle::RuntimeError>(())
/// ```
pub struct PodmanRuntime {
    runner: Arc<dyn TimedRunner>,
    command_timeout: Duration,
    scoped_run: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Inspected {
    id: String,
    name: String,
    state: InspectedState,
    config: Option<InspectedConfig>,
    network_settings: Option<InspectedNetwork>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectedState {
    status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectedConfig {
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectedNetwork {
    ports: Option<BTreeMap<String, Option<Vec<Binding>>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Binding {
    host_ip: String,
    host_port: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Listed {
    names: Vec<String>,
}

impl Inspected {
    fn into_record(self) -> ContainerRecord {
        let state = match self.state.status.as_str() {
            "running" => ContainerState::Running,
            "paused" => ContainerState::Paused,
            "created" | "configured" | "initialized" | "exited" | "stopped" | "stopping"
            | "removing" | "dead" => ContainerState::Stopped,
            _ => ContainerState::Unknown(self.state.status),
        };
        let endpoint = self.network_settings.and_then(loopback_endpoint);
        ContainerRecord {
            id: self.id,
            name: self.name,
            state,
            labels: self
                .config
                .and_then(|config| config.labels)
                .unwrap_or_default(),
            endpoint,
        }
    }
}

fn loopback_endpoint(network: InspectedNetwork) -> Option<SocketAddr> {
    let ports: BTreeSet<u16> = network
        .ports?
        .into_values()
        .flatten()
        .flatten()
        .filter(|binding| binding.host_ip == LOOPBACK)
        .filter_map(|binding| binding.host_port.parse().ok())
        .filter(|port| *port != 0)
        .collect();
    let mut ports = ports.into_iter();
    match (ports.next(), ports.next()) {
        (Some(port), None) => Some(SocketAddr::from((Ipv4Addr::LOCALHOST, port))),
        _ => None,
    }
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_string()).collect()
}

fn failed(subcommand: &str, output: &RunOutput) -> RuntimeError {
    RuntimeError::Failed {
        command: format!("{PROGRAM} {subcommand}"),
        stderr: output.stderr.trim().to_string(),
    }
}

fn unreadable(subcommand: &str, why: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Parse(format!("{PROGRAM} {subcommand}: {why}"))
}

impl PodmanRuntime {
    /// An adapter that gives every command `command_timeout`.
    pub fn new(runner: Arc<dyn TimedRunner>, command_timeout: Duration) -> Self {
        Self {
            runner,
            command_timeout,
            scoped_run: false,
        }
    }

    /// Makes `run` start `podman` in its own systemd user scope, so that stopping the
    /// unit of the creating process does not take the container's port forwarder with it.
    /// Falls back to plain `podman` where `systemd-run` is not installed.
    ///
    /// ```
    /// use harness::model_lifecycle::{DeadlineRunner, PodmanRuntime};
    /// use std::{sync::Arc, time::Duration};
    ///
    /// let _runtime = PodmanRuntime::new(Arc::new(DeadlineRunner), Duration::from_secs(60))
    ///     .scoping_run();
    /// ```
    pub fn scoping_run(mut self) -> Self {
        self.scoped_run = true;
        self
    }

    /// The system `podman` with a 60 s command timeout.
    pub fn system() -> Self {
        Self::new(Arc::new(DeadlineRunner), COMMAND_TIMEOUT).scoping_run()
    }

    fn call(&self, args: &[String]) -> Result<RunOutput, RuntimeError> {
        self.runner
            .run(PROGRAM, args, self.command_timeout)
            .map_err(|error| command_error(args, error))
    }

    fn call_scoped(&self, args: &[String]) -> Result<RunOutput, RuntimeError> {
        if !self.scoped_run {
            return self.call(args);
        }
        let mut wrapped = strings(&SCOPE_ARGS);
        wrapped.push(PROGRAM.to_string());
        wrapped.extend_from_slice(args);
        match self
            .runner
            .run(SCOPE_PROGRAM, &wrapped, self.command_timeout)
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.call(args),
            result => result.map_err(|error| command_error(args, error)),
        }
    }
}

fn command_error(args: &[String], error: io::Error) -> RuntimeError {
    if error.kind() == io::ErrorKind::TimedOut {
        let subcommand = args.first().map(String::as_str).unwrap_or_default();
        RuntimeError::TimedOut(format!("{PROGRAM} {subcommand}"))
    } else {
        RuntimeError::Io(error)
    }
}

impl ModelRuntime for PodmanRuntime {
    fn store_identity(&self) -> Result<String, RuntimeError> {
        let output = self.call(&strings(&[
            "info",
            "--format",
            "{{.Host.ServiceIsRemote}} {{.Store.GraphRoot}}",
        ]))?;
        if !output.success {
            return Err(failed("info", &output));
        }
        let line = output.stdout.trim_end_matches(['\r', '\n']);
        match line.split_once(' ') {
            Some(("true", _)) => Err(RuntimeError::Remote),
            Some(("false", root)) if !root.is_empty() && !root.contains('\n') => {
                Ok(root.to_string())
            }
            _ => Err(unreadable("info", format!("{line:?}"))),
        }
    }

    fn inspect(&self, name: &str) -> Result<Option<ContainerRecord>, RuntimeError> {
        let output = self.call(&strings(&[
            "inspect",
            "--type",
            "container",
            "--format",
            "json",
            name,
        ]))?;
        if !output.success {
            let absent = ["no such container", "no such object"]
                .iter()
                .any(|text| output.stderr.contains(text));
            return if absent {
                Ok(None)
            } else {
                Err(failed("inspect", &output))
            };
        }
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(&output.stdout).map_err(|error| unreadable("inspect", error))?;
        let first = entries
            .into_iter()
            .next()
            .ok_or_else(|| unreadable("inspect", "empty list"))?;
        let inspected: Inspected =
            serde_json::from_value(first).map_err(|error| unreadable("inspect", error))?;
        Ok(Some(inspected.into_record()))
    }

    fn list(&self, domain: &str) -> Result<Vec<String>, RuntimeError> {
        let filter = format!("label={DOMAIN_LABEL}={domain}");
        let output = self.call(&strings(&[
            "ps", "--all", "--filter", &filter, "--format", "json",
        ]))?;
        if !output.success {
            return Err(failed("ps", &output));
        }
        let entries: Vec<Listed> =
            serde_json::from_str(&output.stdout).map_err(|error| unreadable("ps", error))?;
        entries
            .into_iter()
            .map(|entry| {
                entry
                    .names
                    .into_iter()
                    .next()
                    .ok_or_else(|| unreadable("ps", "unnamed entry"))
            })
            .collect()
    }

    fn run(&self, launch: &Launch) -> Result<(), RuntimeError> {
        let mut args = strings(&["run", "-d", "--rm", "--pull=never", "--name", &launch.name]);
        let mut option = |flag: &str, value: String| args.extend([flag.to_string(), value]);
        for (key, value) in &launch.labels {
            option("--label", format!("{key}={value}"));
        }
        option("-p", format!("{LOOPBACK}::{}", launch.port));
        option("--tmpfs", STATE_DIR.to_string());
        option("--stop-signal", "TERM".to_string());
        option("--stop-timeout", launch.stop_grace.as_secs().to_string());
        for device in &launch.devices {
            option("--device", device.clone());
        }
        for volume in &launch.volumes {
            let mode = if volume.read_only { ":ro" } else { "" };
            option(
                "--volume",
                format!("{}:{}{mode}", volume.name, volume.target),
            );
        }
        for (key, value) in &launch.env {
            option("--env", format!("{key}={value}"));
        }
        option("--entrypoint", "/bin/sh".to_string());
        args.extend(strings(&[
            &launch.image,
            "-c",
            deadman_script(),
            "nanna-deadman",
            &launch.heartbeat_ttl.as_secs().to_string(),
            STATE_DIR,
            &launch.stop_grace.as_secs().to_string(),
        ]));
        args.extend(launch.command.iter().cloned());
        let output = self.call_scoped(&args)?;
        if output.success {
            Ok(())
        } else if output.stderr.contains("is already in use") {
            Err(RuntimeError::NameInUse(launch.name.clone()))
        } else if output.stderr.contains("image not known") {
            Err(RuntimeError::ImageMissing(launch.image.clone()))
        } else {
            Err(failed("run", &output))
        }
    }

    fn heartbeat(&self, id: &str) -> Result<Heartbeat, RuntimeError> {
        let output = self.call(&strings(&[
            "exec",
            id,
            "/bin/sh",
            "-c",
            heartbeat_script(),
            "nanna-heartbeat",
            STATE_DIR,
        ]))?;
        if !output.success {
            let gone = ["no such container", "container state improper"]
                .iter()
                .any(|text| output.stderr.contains(text));
            return if gone {
                Ok(Heartbeat::Gone)
            } else {
                Err(failed("exec", &output))
            };
        }
        match output.stdout.trim() {
            "alive" => Ok(Heartbeat::Alive),
            "expired" => Ok(Heartbeat::Expired),
            other => Err(unreadable("exec", format!("{other:?}"))),
        }
    }

    fn remove(&self, id: &str, grace: Duration) -> Result<(), RuntimeError> {
        let output = self.call(&strings(&[
            "rm",
            "--force",
            "--ignore",
            "--volumes",
            "--time",
            &grace.as_secs().to_string(),
            id,
        ]))?;
        if output.success {
            Ok(())
        } else {
            Err(failed("rm", &output))
        }
    }
}
