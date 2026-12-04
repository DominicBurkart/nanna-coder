use super::config::{
    DaemonConfig, DaemonSpec, Timeouts, UNIT_FILE, UNIT_SERVICE, VERSION_LABEL, WIRE_LABEL,
    WIRE_VERSION,
};
use super::error::DaemonError;
use super::podman::{ContainerState, Podman};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// How `ensure` found the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ensured {
    AlreadyRunning,
    Started,
    Created,
}

/// The systemd user manager and the directory holding the Quadlet unit.
///
/// ```
/// use harness::daemon::ensure::Systemd;
///
/// let systemd = Systemd::new("systemctl", "/nonexistent-dir");
/// assert!(!systemd.installed());
/// ```
#[derive(Debug, Clone)]
pub struct Systemd {
    program: PathBuf,
    unit_dir: PathBuf,
}

impl Systemd {
    pub fn new(program: impl Into<PathBuf>, unit_dir: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            unit_dir: unit_dir.into(),
        }
    }

    pub fn from_env() -> Self {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .unwrap_or_else(|| PathBuf::from("/nonexistent"));
        Self::new("systemctl", config_home.join("containers/systemd"))
    }

    pub fn unit_path(&self) -> PathBuf {
        self.unit_dir.join(UNIT_FILE)
    }

    pub fn installed(&self) -> bool {
        self.unit_path().is_file()
    }

    pub fn write_unit(&self, body: &str) -> Result<(), DaemonError> {
        std::fs::create_dir_all(&self.unit_dir)?;
        std::fs::write(self.unit_path(), body)?;
        Ok(())
    }

    pub fn remove_unit(&self) -> Result<bool, DaemonError> {
        match std::fs::remove_file(self.unit_path()) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn run(&self, args: &[&str]) -> Result<String, DaemonError> {
        let output = tokio::process::Command::new(&self.program)
            .arg("--user")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| DaemonError::Unit(format!("cannot run systemctl: {e}")))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            Err(DaemonError::Unit(format!(
                "systemctl --user {} failed ({}): {}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    pub async fn start(&self) -> Result<(), DaemonError> {
        self.run(&["start", UNIT_SERVICE]).await.map(|_| ())
    }
}

/// Everything `ensure` and the management commands need.
#[derive(Debug, Clone)]
pub struct Env {
    pub podman: Podman,
    pub systemd: Systemd,
    pub config: DaemonConfig,
    pub timeouts: Timeouts,
}

impl Env {
    pub fn from_env() -> Self {
        Self {
            podman: Podman::new(),
            systemd: Systemd::from_env(),
            config: DaemonConfig::from_env(),
            timeouts: Timeouts::from_env(),
        }
    }
}

/// Compare a daemon container's labels with this client build.
///
/// A different wire number or a missing label is an error; a different
/// package version with the same wire number is only a warning.
///
/// ```
/// use harness::daemon::ensure::check_labels;
/// use std::collections::HashMap;
///
/// assert!(check_labels("d", &HashMap::new()).is_err());
/// ```
pub fn check_labels(
    name: &str,
    labels: &HashMap<String, String>,
) -> Result<Option<String>, DaemonError> {
    let ours = env!("CARGO_PKG_VERSION");
    let (Some(version), Some(wire)) = (labels.get(VERSION_LABEL), labels.get(WIRE_LABEL)) else {
        return Err(DaemonError::VersionMismatch(format!(
            "the container {name} has no {VERSION_LABEL}/{WIRE_LABEL} labels, so it was not created by nanna {ours}; run `nanna daemon restart` to replace it"
        )));
    };
    if wire.parse::<u32>().ok() != Some(WIRE_VERSION) {
        let side = match wire.parse::<u32>() {
            Ok(n) if n > WIRE_VERSION => "newer than this client",
            _ => "older than this client",
        };
        return Err(DaemonError::VersionMismatch(format!(
            "the daemon {name} is {version} (wire {wire}), {side} ({ours}, wire {WIRE_VERSION}); run `nanna daemon restart` to replace the container with the current image"
        )));
    }
    if version == ours {
        Ok(None)
    } else {
        Ok(Some(format!(
            "the daemon {name} is {version} and this client is {ours}; the wire protocol matches, continuing"
        )))
    }
}

/// One readiness probe: does the socket answer a `ping`?
pub async fn probe(env: &Env, within: std::time::Duration) -> bool {
    let attempt = async {
        let mut command = env
            .podman
            .attach_command(&env.config.name, &env.config.socket, "probe");
        command.stderr(Stdio::null());
        let mut child = command.spawn().ok()?;
        let mut stdin = child.stdin.take()?;
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"nanna-probe\",\"method\":\"ping\"}\n")
            .await
            .ok()?;
        let mut lines = BufReader::new(child.stdout.take()?).lines();
        let line = lines.next_line().await.ok()??;
        let value: serde_json::Value = serde_json::from_str(&line).ok()?;
        (value["id"] == "nanna-probe").then_some(())
    };
    matches!(tokio::time::timeout(within, attempt).await, Ok(Some(())))
}

/// Wait until the daemon answers, failing early if its container stops.
pub async fn wait_ready(env: &Env) -> Result<(), DaemonError> {
    let deadline = Instant::now() + env.timeouts.ready;
    loop {
        if env.podman.container_state(&env.config.name).await? != ContainerState::Running {
            return Err(DaemonError::Exited {
                name: env.config.name.clone(),
                logs: env.podman.logs_tail(&env.config.name).await,
            });
        }
        if probe(env, std::time::Duration::from_secs(3)).await {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(DaemonError::NotReady {
                name: env.config.name.clone(),
                secs: env.timeouts.ready.as_secs(),
                logs: env.podman.logs_tail(&env.config.name).await,
            });
        }
        tokio::time::sleep(env.timeouts.poll).await;
    }
}

async fn mounted_repos(env: &Env) -> Result<Vec<String>, DaemonError> {
    let prefix = &env.config.repo_prefix;
    Ok(env
        .podman
        .volumes_with_prefix(prefix)
        .await?
        .into_iter()
        .map(|volume| volume[prefix.len()..].to_string())
        .collect())
}

async fn create(env: &Env) -> Result<(), DaemonError> {
    let c = &env.config;
    if !env.podman.volume_exists(&c.config_volume).await? {
        return Err(DaemonError::MissingVolume {
            volume: c.config_volume.clone(),
            fix: "Run: nanna daemon catalog install".to_string(),
        });
    }
    if let Some(pod) = &c.pod {
        if !env.podman.pod_exists(pod).await? {
            return Err(DaemonError::MissingPod { pod: pod.clone() });
        }
    }
    let repos = mounted_repos(env).await?;
    let cargo = env.podman.volume_exists(&c.cargo_volume).await?;
    if !cargo {
        tracing::warn!(volume = %c.cargo_volume, "the cargo-home volume does not exist; the cargo tools stay unavailable. Run `nanna daemon cargo vendor`, then `nanna daemon restart`");
    }
    let args = DaemonSpec::new(c.clone(), repos, cargo).run_args()?;
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let created = env.podman.capture_with(&refs, env.timeouts.start).await?;
    if created.success {
        return Ok(());
    }
    if env.podman.container_state(&c.name).await? != ContainerState::Absent {
        tracing::info!("another launcher created {} first; using it", c.name);
        return Ok(());
    }
    Err(DaemonError::Runtime {
        command: "podman run".to_string(),
        status: created.status,
        stderr: created.stderr,
    })
}

async fn prune_worktrees(env: &Env) {
    for repo in mounted_repos(env).await.unwrap_or_default() {
        let path = format!("/repos/{repo}");
        let pruned = env
            .podman
            .capture(&[
                "exec",
                &env.config.name,
                "git",
                "-C",
                &path,
                "worktree",
                "prune",
            ])
            .await;
        if !matches!(pruned, Ok(ref c) if c.success) {
            tracing::warn!(%path, "could not prune stale worktree records; continuing");
        }
    }
}

async fn start_stopped(env: &Env) -> Result<(), DaemonError> {
    if env.systemd.installed() {
        env.systemd.start().await
    } else {
        env.podman
            .capture_with(&["start", &env.config.name], env.timeouts.start)
            .await
            .and_then(|c| {
                if c.success {
                    Ok(())
                } else {
                    Err(DaemonError::Runtime {
                        command: "podman start".to_string(),
                        status: c.status,
                        stderr: c.stderr,
                    })
                }
            })
    }
}

/// Make sure the daemon runs and answers; never replaces a running one.
///
/// A stopped container is started, a missing one is created (through the
/// installed unit when there is one), and the version labels are checked
/// before anything is trusted.
pub async fn ensure(env: &Env) -> Result<Ensured, DaemonError> {
    let name = &env.config.name;
    let state = env.podman.container_state(name).await?;
    let outcome = match state {
        ContainerState::Running => Ensured::AlreadyRunning,
        ContainerState::Stopped => {
            warn_on(check_labels(name, &env.podman.labels(name).await?)?);
            start_stopped(env).await?;
            Ensured::Started
        }
        ContainerState::Absent if env.systemd.installed() => {
            env.systemd.start().await?;
            Ensured::Created
        }
        ContainerState::Absent => {
            create(env).await?;
            Ensured::Created
        }
    };
    if outcome == Ensured::AlreadyRunning {
        warn_on(check_labels(name, &env.podman.labels(name).await?)?);
    }
    wait_ready(env).await?;
    if outcome != Ensured::AlreadyRunning {
        warn_on(check_labels(name, &env.podman.labels(name).await?)?);
        prune_worktrees(env).await;
    }
    Ok(outcome)
}

fn warn_on(warning: Option<String>) {
    if let Some(text) = warning {
        tracing::warn!("{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(version: &str, wire: &str) -> HashMap<String, String> {
        HashMap::from([
            (VERSION_LABEL.to_string(), version.to_string()),
            (WIRE_LABEL.to_string(), wire.to_string()),
        ])
    }

    #[test]
    fn matching_labels_pass_silently() {
        let ours = env!("CARGO_PKG_VERSION");
        assert_eq!(
            check_labels("d", &labels(ours, &WIRE_VERSION.to_string())).unwrap(),
            None
        );
    }

    #[test]
    fn a_version_difference_with_the_same_wire_is_a_warning() {
        let warning = check_labels("d", &labels("0.0.1-other", &WIRE_VERSION.to_string())).unwrap();
        assert!(warning.unwrap().contains("0.0.1-other"));
    }

    #[test]
    fn a_wire_difference_names_both_sides_and_the_fix() {
        let error = check_labels("d", &labels("9.9.9", "2"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("newer"), "{error}");
        assert!(error.contains("nanna daemon restart"), "{error}");
        let error = check_labels("d", &labels("0.0.1", "0"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("older"), "{error}");
        assert!(check_labels("d", &labels("0.0.1", "x")).is_err());
    }

    #[test]
    fn unlabelled_containers_are_refused() {
        let error = check_labels("d", &HashMap::new()).unwrap_err();
        assert!(error.is_fatal());
    }

    #[test]
    fn units_are_written_and_removed_under_the_unit_directory() {
        let dir = tempfile::tempdir().unwrap();
        let systemd = Systemd::new("systemctl", dir.path().join("a/b"));
        assert!(!systemd.installed());
        systemd.write_unit("x").unwrap();
        assert!(systemd.installed());
        assert!(systemd.remove_unit().unwrap());
        assert!(!systemd.remove_unit().unwrap());
    }
}
