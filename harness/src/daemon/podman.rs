use super::error::DaemonError;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether the daemon container exists and runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerState {
    Absent,
    Stopped,
    Running,
}

/// Thin wrapper over the `podman` executable. The program is looked up on
/// `PATH` unless a path is given, which is how tests substitute a fake.
///
/// ```
/// use harness::daemon::Podman;
///
/// let podman = Podman::new();
/// assert_eq!(podman.program().to_str(), Some("podman"));
/// ```
#[derive(Debug, Clone)]
pub struct Podman {
    program: PathBuf,
}

impl Default for Podman {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Captured {
    pub success: bool,
    pub status: String,
    pub stdout: String,
    pub stderr: String,
}

impl Podman {
    pub fn new() -> Self {
        Self {
            program: PathBuf::from("podman"),
        }
    }

    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    pub fn program(&self) -> &std::path::Path {
        &self.program
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.kill_on_drop(true);
        command
    }

    fn missing(&self, error: std::io::Error) -> DaemonError {
        if error.kind() == std::io::ErrorKind::NotFound {
            DaemonError::RuntimeMissing(self.program.display().to_string())
        } else {
            DaemonError::Io(error)
        }
    }

    pub async fn capture(&self, args: &[&str]) -> Result<Captured, DaemonError> {
        self.capture_with(args, COMMAND_TIMEOUT).await
    }

    pub async fn capture_with(
        &self,
        args: &[&str],
        limit: Duration,
    ) -> Result<Captured, DaemonError> {
        let mut command = self.command();
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().map_err(|e| self.missing(e))?;
        let output = tokio::time::timeout(limit, child.wait_with_output())
            .await
            .map_err(|_| DaemonError::TimedOut {
                command: format!("podman {}", args.join(" ")),
                after: limit,
            })??;
        Ok(Captured {
            success: output.status.success(),
            status: output.status.to_string(),
            stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }

    pub async fn require(&self, args: &[&str]) -> Result<String, DaemonError> {
        let captured = self.capture(args).await?;
        if captured.success {
            Ok(captured.stdout)
        } else {
            Err(DaemonError::Runtime {
                command: format!("podman {}", args.join(" ")),
                status: captured.status,
                stderr: captured.stderr,
            })
        }
    }

    pub async fn container_state(&self, name: &str) -> Result<ContainerState, DaemonError> {
        if !self.capture(&["container", "exists", name]).await?.success {
            return Ok(ContainerState::Absent);
        }
        let running = self
            .capture(&["inspect", "--format", "{{.State.Running}}", name])
            .await?;
        Ok(if running.success && running.stdout == "true" {
            ContainerState::Running
        } else {
            ContainerState::Stopped
        })
    }

    pub async fn labels(&self, name: &str) -> Result<HashMap<String, String>, DaemonError> {
        let json = self
            .require(&["inspect", "--format", "{{json .Config.Labels}}", name])
            .await?;
        Ok(
            serde_json::from_str::<Option<HashMap<String, String>>>(&json)
                .ok()
                .flatten()
                .unwrap_or_default(),
        )
    }

    pub async fn volume_exists(&self, name: &str) -> Result<bool, DaemonError> {
        Ok(self.capture(&["volume", "exists", name]).await?.success)
    }

    pub async fn pod_exists(&self, name: &str) -> Result<bool, DaemonError> {
        Ok(self.capture(&["pod", "exists", name]).await?.success)
    }

    pub async fn volumes_with_prefix(&self, prefix: &str) -> Result<Vec<String>, DaemonError> {
        let listing = self
            .require(&["volume", "ls", "--format", "{{.Name}}"])
            .await?;
        let mut names: Vec<String> = listing
            .lines()
            .map(str::trim)
            .filter(|n| n.starts_with(prefix) && n.len() > prefix.len())
            .map(str::to_string)
            .collect();
        names.sort();
        Ok(names)
    }

    pub async fn logs_tail(&self, name: &str) -> String {
        match self.capture(&["logs", "--tail", "20", name]).await {
            Ok(c) => format!("{}\n{}", c.stdout, c.stderr).trim().to_string(),
            Err(_) => String::new(),
        }
    }

    pub fn attach_command(&self, name: &str, socket: &str, client: &str) -> Command {
        let mut command = self.command();
        command
            .args(["exec", "-i", name, "/bin/nanna", "mcp-attach", "--socket"])
            .arg(socket)
            .args(["--client", client])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}
