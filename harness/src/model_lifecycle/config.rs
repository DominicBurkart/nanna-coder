use super::LifecycleError;
use std::time::Duration;

const LONGEST_SHELL_SECONDS: u64 = 0x7fff_ffff;

/// Time bounds of the model container lifecycle.
///
/// ```
/// use harness::model_lifecycle::LifecycleConfig;
/// use std::time::Duration;
///
/// let config = LifecycleConfig::default();
/// assert_eq!(config.heartbeat_ttl, Duration::from_secs(120));
/// assert!(config.validate().is_ok());
///
/// let too_rare = LifecycleConfig {
///     heartbeat_interval: Duration::from_secs(31),
///     ..config
/// };
/// assert!(too_rare.validate().is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleConfig {
    /// How long a container survives without a heartbeat. Whole seconds, at most
    /// `i32::MAX`.
    pub heartbeat_ttl: Duration,
    /// Time between heartbeats; at most a quarter of `heartbeat_ttl`.
    pub heartbeat_interval: Duration,
    /// Time between the stop signal and the kill. Whole seconds, at most `i32::MAX`.
    pub stop_grace: Duration,
    /// Longest wait for a container to become ready.
    pub startup_timeout: Duration,
    /// Longest wait for a lock.
    pub lock_timeout: Duration,
    /// Time between attempts of the health wait and between watchdog rounds.
    pub poll_interval: Duration,
    /// Longest wait for a new watchdog to report ready.
    pub watchdog_start_timeout: Duration,
}

impl LifecycleConfig {
    /// Checks every rule, returning [`LifecycleError::InvalidConfig`] for the first broken one.
    pub fn validate(&self) -> Result<(), LifecycleError> {
        let whole = |duration: Duration| duration.subsec_nanos() == 0;
        let fits_shell = |duration: Duration| duration.as_secs() <= LONGEST_SHELL_SECONDS;
        let quarter_holds = self
            .heartbeat_interval
            .checked_mul(4)
            .is_some_and(|four| four <= self.heartbeat_ttl);
        let rules = [
            (
                whole(self.heartbeat_ttl) && self.heartbeat_ttl >= Duration::from_secs(1),
                "heartbeat_ttl must be whole seconds and at least 1 s",
            ),
            (
                !self.heartbeat_interval.is_zero() && quarter_holds,
                "heartbeat_interval must be above zero and at most a quarter of heartbeat_ttl",
            ),
            (whole(self.stop_grace), "stop_grace must be whole seconds"),
            (
                fits_shell(self.heartbeat_ttl) && fits_shell(self.stop_grace),
                "heartbeat_ttl and stop_grace must be at most 2147483647 s",
            ),
            (
                !self.startup_timeout.is_zero(),
                "startup_timeout must be above zero",
            ),
            (
                !self.lock_timeout.is_zero(),
                "lock_timeout must be above zero",
            ),
            (
                !self.poll_interval.is_zero(),
                "poll_interval must be above zero",
            ),
            (
                !self.watchdog_start_timeout.is_zero(),
                "watchdog_start_timeout must be above zero",
            ),
        ];
        match rules.iter().find(|(holds, _)| !holds) {
            Some((_, rule)) => Err(LifecycleError::InvalidConfig((*rule).to_string())),
            None => Ok(()),
        }
    }
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            heartbeat_ttl: Duration::from_secs(120),
            heartbeat_interval: Duration::from_secs(30),
            stop_grace: Duration::from_secs(10),
            startup_timeout: Duration::from_secs(120),
            lock_timeout: Duration::from_secs(300),
            poll_interval: Duration::from_secs(1),
            watchdog_start_timeout: Duration::from_secs(10),
        }
    }
}
