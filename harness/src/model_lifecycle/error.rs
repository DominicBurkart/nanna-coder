use super::ContainerState;
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("container name {0} is already in use")]
    NameInUse(String),
    #[error("image {0} is not present locally")]
    ImageMissing(String),
    #[error("remote podman is not supported")]
    Remote,
    #[error("`{0}` timed out")]
    TimedOut(String),
    #[error("`{command}` failed: {stderr}")]
    Failed { command: String, stderr: String },
    #[error("unreadable runtime output: {0}")]
    Parse(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error("invalid model name: {0}")]
    InvalidModel(String),
    #[error("invalid model spec: {0}")]
    InvalidSpec(String),
    #[error("invalid lifecycle configuration: {0}")]
    InvalidConfig(String),
    #[error("model lifecycle is not supported here: {0}")]
    Unsupported(String),
    #[error("unusable lock directory {path}: {reason}")]
    LockDirectory { path: PathBuf, reason: String },
    #[error("lock directory belongs to podman store {recorded}, not {found}")]
    StoreMismatch { recorded: String, found: String },
    #[error("timed out waiting for lock {path}")]
    LockTimeout { path: PathBuf },
    #[error("no watchdog: {0}")]
    WatchdogUnavailable(String),
    #[error("container {name} was not created by this lock domain for this model")]
    NotOwned { name: String },
    #[error("container {name} is in state {state:?}")]
    UnusableState { name: String, state: ContainerState },
    #[error("container {name} is held with a different spec")]
    SpecConflict { name: String },
    #[error("container {name} exited during startup")]
    Exited { name: String },
    #[error("model {model} is not available to the server")]
    ModelMissing { model: String },
    #[error("container {name} is not healthy: {reason}")]
    Unhealthy { name: String, reason: String },
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
