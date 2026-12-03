use super::config::SpecError;
use std::time::Duration;

/// Everything that can stop the daemon from being started or reached.
///
/// ```
/// use harness::daemon::DaemonError;
///
/// let error = DaemonError::RuntimeMissing("podman".into());
/// assert!(error.is_fatal());
/// assert!(error.to_string().contains("podman"));
/// ```
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("the container runtime `{0}` was not found on PATH; nanna runs only inside containers (see scripts/install.sh)")]
    RuntimeMissing(String),
    #[error("`{command}` failed ({status}): {stderr}")]
    Runtime {
        command: String,
        status: String,
        stderr: String,
    },
    #[error("`{command}` did not finish within {after:?}")]
    TimedOut { command: String, after: Duration },
    #[error(transparent)]
    Spec(#[from] SpecError),
    #[error("the volume {volume} is missing; refusing to start without it. {fix}")]
    MissingVolume { volume: String, fix: String },
    #[error("the pod {pod} does not exist; run scripts/install.sh to create it")]
    MissingPod { pod: String },
    #[error("{0}")]
    VersionMismatch(String),
    #[error("the daemon {name} did not answer within {secs}s; last log lines:\n{logs}")]
    NotReady {
        name: String,
        secs: u64,
        logs: String,
    },
    #[error("the daemon {name} stopped while starting; last log lines:\n{logs}")]
    Exited { name: String, logs: String },
    #[error("refusing: {0}")]
    Refused(String),
    #[error("{0}")]
    Unit(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl DaemonError {
    /// Whether retrying with the same configuration cannot help.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::RuntimeMissing(_)
                | Self::Spec(_)
                | Self::MissingVolume { .. }
                | Self::MissingPod { .. }
                | Self::VersionMismatch(_)
                | Self::Refused(_)
                | Self::Unit(_)
        )
    }
}
