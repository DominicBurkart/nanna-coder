use super::{HybridPolicy, PolicyError};
use std::ffi::OsString;
use thiserror::Error;

/// Slots a server runs at once unless told otherwise. Tasks that share one local
/// model wait for each other, and on a CPU eight of them can make an audit wait
/// past its timeout.
pub const DEFAULT_SERVER_CONCURRENCY: usize = 2;
/// Overrides [`DEFAULT_SERVER_CONCURRENCY`].
pub const MAX_CONCURRENT_TASKS_ENV: &str = "NANNA_MAX_CONCURRENT_TASKS";
/// Share of the slots that takes the newest tasks.
pub const NEWEST_SHARE_ENV: &str = "NANNA_NEWEST_SHARE";
/// Cap on running tasks per repository.
pub const MAX_PER_REPO_ENV: &str = "NANNA_MAX_PER_REPO";

/// A scheduling setting that cannot be used.
#[derive(Debug, Error, PartialEq)]
pub enum SchedulingError {
    #[error("{name} is not a number: {value:?}")]
    NotANumber { name: &'static str, value: String },
    #[error("{0} must be at least 1")]
    Zero(&'static str),
    #[error(transparent)]
    Policy(#[from] PolicyError),
}

/// The scheduling settings given on the command line.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SchedulingFlags {
    pub max_concurrent_tasks: Option<usize>,
    pub newest_share: Option<f32>,
    pub max_per_repo: Option<usize>,
}

/// How a server schedules tasks: a flag wins over its variable, which wins over
/// the default.
///
/// ```
/// use nanna::scheduler::{SchedulingConfig, SchedulingFlags};
///
/// let flags = SchedulingFlags { max_per_repo: Some(1), ..SchedulingFlags::default() };
/// let config = SchedulingConfig::resolve(flags, &|name| {
///     (name == "NANNA_MAX_CONCURRENT_TASKS").then(|| "4".into())
/// })
/// .unwrap();
/// assert_eq!(config.max_concurrent_tasks(), 4);
/// assert_eq!(config.policy().caps(4), (2, 2));
/// assert_eq!(config.policy().max_per_repo(), Some(1));
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct SchedulingConfig {
    max_concurrent_tasks: usize,
    policy: HybridPolicy,
}

fn setting<T: std::str::FromStr>(
    flag: Option<T>,
    name: &'static str,
    lookup: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<T>, SchedulingError> {
    let raw = lookup(name).filter(|raw| !raw.is_empty());
    match (flag, raw) {
        (Some(value), _) => Ok(Some(value)),
        (None, None) => Ok(None),
        (None, Some(raw)) => {
            let value = raw.to_string_lossy().into_owned();
            match value.trim().parse() {
                Ok(parsed) => Ok(Some(parsed)),
                Err(_) => Err(SchedulingError::NotANumber { name, value }),
            }
        }
    }
}

fn positive(value: Option<usize>, name: &'static str) -> Result<Option<usize>, SchedulingError> {
    match value {
        Some(0) => Err(SchedulingError::Zero(name)),
        other => Ok(other),
    }
}

impl SchedulingConfig {
    /// Resolve `flags` against the environment read through `lookup`. With one
    /// slot the default share is 0, so that old work is not starved.
    pub fn resolve(
        flags: SchedulingFlags,
        lookup: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self, SchedulingError> {
        let slots = setting(flags.max_concurrent_tasks, MAX_CONCURRENT_TASKS_ENV, lookup)?;
        let max_concurrent_tasks =
            positive(slots, MAX_CONCURRENT_TASKS_ENV)?.unwrap_or(DEFAULT_SERVER_CONCURRENCY);
        let share = setting(flags.newest_share, NEWEST_SHARE_ENV, lookup)?;
        let fallback = if max_concurrent_tasks == 1 { 0.0 } else { 0.5 };
        let per_repo = setting(flags.max_per_repo, MAX_PER_REPO_ENV, lookup)?;
        let policy = HybridPolicy::new(share.unwrap_or(fallback))?
            .with_max_per_repo(positive(per_repo, MAX_PER_REPO_ENV)?);
        Ok(Self {
            max_concurrent_tasks,
            policy,
        })
    }

    /// Tasks run at once.
    pub fn max_concurrent_tasks(&self) -> usize {
        self.max_concurrent_tasks
    }

    /// The policy that picks the next task.
    pub fn policy(&self) -> &HybridPolicy {
        &self.policy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            let found = pairs.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| OsString::from(value))
        }
    }

    fn resolve(
        flags: SchedulingFlags,
        pairs: &[(&str, &str)],
    ) -> Result<SchedulingConfig, SchedulingError> {
        SchedulingConfig::resolve(flags, &env(pairs))
    }

    #[test]
    fn defaults_are_two_slots_split_evenly_without_a_repo_cap() {
        let config = resolve(SchedulingFlags::default(), &[(NEWEST_SHARE_ENV, "")]).unwrap();
        assert_eq!(config.max_concurrent_tasks(), DEFAULT_SERVER_CONCURRENCY);
        assert_eq!(config.policy().caps(2), (1, 1));
        assert_eq!(config.policy().max_per_repo(), None);
    }

    #[test]
    fn a_single_slot_serves_the_oldest_unless_a_share_is_given() {
        let one = [(MAX_CONCURRENT_TASKS_ENV, "1")];
        let config = resolve(SchedulingFlags::default(), &one).unwrap();
        assert_eq!(config.policy().caps(1), (0, 1));
        let flags = SchedulingFlags {
            newest_share: Some(1.0),
            ..SchedulingFlags::default()
        };
        let config = resolve(flags, &one).unwrap();
        assert_eq!(config.policy().caps(1), (1, 0));
    }

    #[test]
    fn flags_win_over_variables() {
        let pairs = [
            (MAX_CONCURRENT_TASKS_ENV, "7"),
            (NEWEST_SHARE_ENV, "nonsense"),
            (MAX_PER_REPO_ENV, "3"),
        ];
        let flags = SchedulingFlags {
            max_concurrent_tasks: Some(4),
            newest_share: Some(0.25),
            max_per_repo: Some(2),
        };
        let config = resolve(flags, &pairs).unwrap();
        assert_eq!(config.max_concurrent_tasks(), 4);
        assert_eq!(config.policy().newest_share(), 0.25);
        assert_eq!(config.policy().max_per_repo(), Some(2));
    }

    #[test]
    fn unusable_values_are_refused() {
        let refused = |pairs: &[(&str, &str)]| {
            resolve(SchedulingFlags::default(), pairs)
                .unwrap_err()
                .to_string()
        };
        for name in [MAX_CONCURRENT_TASKS_ENV, MAX_PER_REPO_ENV] {
            assert!(refused(&[(name, "0")]).contains(name));
            assert!(refused(&[(name, "-1")]).contains(name));
        }
        assert!(refused(&[(NEWEST_SHARE_ENV, "x")]).contains(NEWEST_SHARE_ENV));
        assert!(refused(&[(NEWEST_SHARE_ENV, "2")]).contains("0.0..=1.0"));
    }
}
