mod config;
mod deadman;
mod domain;
mod error;
pub mod fake;
mod leaser;
mod lock;
mod model;
mod podman;
mod probe;
mod runtime;
#[cfg(unix)]
mod sys;
mod timer;
mod transaction;
mod watchdog;

pub use config::LifecycleConfig;
pub use deadman::{deadman_script, heartbeat_script, STATE_DIR};
pub use domain::{HostFacts, LockDomain};
pub use error::{LifecycleError, RuntimeError};
pub use leaser::{ModelLease, ModelLeaser, Released};
pub use model::{ModelKey, ModelSpec, NamedVolume};
pub use podman::{DeadlineRunner, PodmanRuntime, TimedRunner};
pub use probe::{HealthProbe, OllamaProbe, Readiness};
pub use runtime::{
    ContainerRecord, ContainerState, Heartbeat, Launch, ModelRuntime, DOMAIN_LABEL, MANAGED_LABEL,
    MODEL_LABEL, SPEC_LABEL,
};
pub use timer::{MonotonicTimer, Timer};
pub use watchdog::{
    detach_watchdog, run_watchdog, watchdog_main, ProcessSpawner, WatchdogExit, WatchdogRequest,
    WatchdogSpawner, WATCHDOG_READY, WATCHDOG_SUBCOMMAND,
};
