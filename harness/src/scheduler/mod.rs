//! Backlog queue and hybrid FIFO/LIFO scheduler behind [`crate::task::TaskManager`].
//!
//! Submissions past the concurrency limit are queued rather than rejected.
//! The queue is an ordered structure keyed by submission time plus a
//! monotonic sequence number; a [`SchedulingPolicy`] decides which queued
//! entry takes a freed slot. The default [`HybridPolicy`] splits the slots
//! between a cursor that serves the newest work (fast wins) and one that
//! serves the oldest (the long tail), so neither starves the other.
//!
//! Queued entries can be persisted through a [`QueueStore`] so that a
//! rebuilt manager resumes the same backlog, and can be parked with a
//! `not_before` instant (see [`parked_until`]) so that work outside a
//! human-availability window waits without occupying a slot.
//!
//! ```
//! use chrono::Utc;
//! use harness::scheduler::{HybridPolicy, QueuedTask, SchedulingPolicy, Side, SlotState, TaskQueue};
//! use std::path::PathBuf;
//!
//! let policy = HybridPolicy::new(0.5).unwrap();
//! let mut queue = TaskQueue::new();
//! for n in 0..3 {
//!     queue.push(QueuedTask::new(format!("task {n}"), PathBuf::from("/repo"), "HEAD", "model", 10));
//! }
//! let mut slots = SlotState::new(2);
//! let now = Utc::now();
//!
//! let first = policy.next(queue.entries(), &slots, now).unwrap();
//! assert_eq!(first.side, Side::Oldest);
//! let taken = queue.remove_at(first.index);
//! slots.occupy(first.side, &taken.repo_path);
//!
//! let second = policy.next(queue.entries(), &slots, now).unwrap();
//! assert_eq!(second.side, Side::Newest);
//! assert_eq!(queue.entries()[second.index].description, "task 2");
//! ```

mod dispatch;
mod metrics;
mod park;
mod policy;
mod queue;
mod store;

pub use dispatch::{BoxFuture, CancelOutcome, Dispatcher, Launcher};
pub use metrics::QueueMetrics;
pub use park::parked_until;
pub use policy::{HybridPolicy, PolicyError, SchedulingPolicy, Selection, Side, SlotState};
pub use queue::TaskQueue;
pub use store::{
    default_queue_path, queue_path_from, InMemoryQueueStore, JsonlQueueStore, QueueStore,
    QueueStoreError, QUEUE_PATH_ENV,
};

use crate::task::TaskId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// Where a queued task came from when it was ingested from a backlog rather
/// than submitted directly. Used to deduplicate ingestion runs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskOrigin {
    /// GitHub repository in `owner/name` form.
    pub repo: String,
    /// Issue number within that repository.
    pub issue: u64,
}

impl fmt::Display for TaskOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.issue)
    }
}

/// What a queued entry launches. `Repo` is every ordinary task: a worktree of
/// `repo_path`, a scope check against the audited repository and a row in the
/// persisted queue. `Librarian` is the session librarian: it has no repository,
/// no worktree and no scope check, it runs only through the pi container route,
/// and its entry is never persisted, so a restart cannot restore and re-audit it.
///
/// ```
/// use harness::scheduler::LaunchTarget;
///
/// assert_eq!(LaunchTarget::default(), LaunchTarget::Repo);
/// assert!(LaunchTarget::Repo.persisted());
/// assert!(!LaunchTarget::Librarian.persisted());
/// assert_eq!(serde_json::to_string(&LaunchTarget::Librarian).unwrap(), "\"librarian\"");
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchTarget {
    #[default]
    Repo,
    Librarian,
}

impl LaunchTarget {
    /// Whether an entry with this target may be written to the queue store.
    pub const fn persisted(self) -> bool {
        matches!(self, LaunchTarget::Repo)
    }

    fn is_repo(&self) -> bool {
        matches!(self, LaunchTarget::Repo)
    }
}

/// A task waiting for a slot. This is the unit the queue orders, the policy
/// selects and the store persists; the runtime state of a dispatched task
/// lives in [`crate::task::Task`].
///
/// Entries are ordered by `(submitted_at, seq)`. `seq` is assigned by
/// [`TaskQueue::push`] and only breaks ties between identical timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedTask {
    pub id: TaskId,
    pub description: String,
    pub repo_path: PathBuf,
    pub branch: String,
    pub model: String,
    pub max_iterations: usize,
    pub submitted_at: DateTime<Utc>,
    pub seq: u64,
    /// Earliest instant the task may be dispatched. `None` means immediately.
    #[serde(default)]
    pub not_before: Option<DateTime<Utc>>,
    /// Agent identity the task should run under, when known.
    #[serde(default)]
    pub identity_hint: Option<String>,
    /// Backlog origin, when the task was ingested rather than submitted.
    #[serde(default)]
    pub origin: Option<TaskOrigin>,
    /// Where the entry sits in its session tree. Absent for entries written
    /// before lineage existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<crate::hub::lineage::Lineage>,
    /// Caller-chosen idempotency key, unique per identity. Absent for entries
    /// written before the key existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ref: Option<String>,
    /// Effect class the caller's request was audited at, so a restore audits
    /// the same request. Absent for entries written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_effect: Option<crate::effects::EffectClass>,
    /// Development loop the caller's request was audited at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_loop: Option<crate::identity::DevLoop>,
    /// What the entry launches. Entries written before the field existed are `Repo`.
    #[serde(default, skip_serializing_if = "LaunchTarget::is_repo")]
    pub launch: LaunchTarget,
}

impl QueuedTask {
    /// Build an entry submitted now with a fresh id and no parking, identity
    /// or origin.
    pub fn new(
        description: impl Into<String>,
        repo_path: PathBuf,
        branch: impl Into<String>,
        model: impl Into<String>,
        max_iterations: usize,
    ) -> Self {
        Self {
            id: TaskId::new(),
            description: description.into(),
            repo_path,
            branch: branch.into(),
            model: model.into(),
            max_iterations,
            submitted_at: Utc::now(),
            seq: 0,
            not_before: None,
            identity_hint: None,
            origin: None,
            lineage: None,
            client_ref: None,
            requested_effect: None,
            dev_loop: None,
            launch: LaunchTarget::Repo,
        }
    }

    /// Record the effect class and loop the request was audited at.
    pub fn with_audited_request(
        mut self,
        requested_effect: Option<crate::effects::EffectClass>,
        dev_loop: Option<crate::identity::DevLoop>,
    ) -> Self {
        self.requested_effect = requested_effect;
        self.dev_loop = dev_loop;
        self
    }

    /// Record the caller's idempotency key.
    pub fn with_client_ref(mut self, client_ref: Option<String>) -> Self {
        self.client_ref = client_ref;
        self
    }

    /// Choose what the entry launches.
    pub fn with_launch(mut self, launch: LaunchTarget) -> Self {
        self.launch = launch;
        self
    }

    /// Record where the entry sits in its session tree.
    pub fn with_lineage(mut self, lineage: Option<crate::hub::lineage::Lineage>) -> Self {
        self.lineage = lineage;
        self
    }

    /// Park the entry until `not_before`.
    pub fn with_not_before(mut self, not_before: Option<DateTime<Utc>>) -> Self {
        self.not_before = not_before;
        self
    }

    /// Attach the identity the task should run under.
    pub fn with_identity_hint(mut self, identity_hint: Option<String>) -> Self {
        self.identity_hint = identity_hint;
        self
    }

    /// Record the backlog origin of the entry.
    pub fn with_origin(mut self, origin: Option<TaskOrigin>) -> Self {
        self.origin = origin;
        self
    }

    /// Whether the entry may be dispatched at `now`.
    pub fn is_ready(&self, now: DateTime<Utc>) -> bool {
        self.not_before.is_none_or(|t| t <= now)
    }

    fn order_key(&self) -> (DateTime<Utc>, u64) {
        (self.submitted_at, self.seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_displays_as_repo_and_issue() {
        let origin = TaskOrigin {
            repo: "owner/name".to_string(),
            issue: 42,
        };
        assert_eq!(origin.to_string(), "owner/name#42");
    }

    #[test]
    fn builders_set_optional_fields() {
        let now = Utc::now();
        let origin = TaskOrigin {
            repo: "o/n".to_string(),
            issue: 1,
        };
        let task = QueuedTask::new("d", PathBuf::from("/r"), "main", "m", 3)
            .with_not_before(Some(now))
            .with_identity_hint(Some("dev".to_string()))
            .with_origin(Some(origin.clone()));
        assert_eq!(task.not_before, Some(now));
        assert_eq!(task.identity_hint.as_deref(), Some("dev"));
        assert_eq!(task.origin, Some(origin));
        assert_eq!(task.max_iterations, 3);
        assert_eq!(task.branch, "main");
        assert_eq!(task.model, "m");
    }

    #[test]
    fn client_ref_round_trips_through_the_store_encoding() {
        let task = QueuedTask::new("d", PathBuf::from("/r"), "HEAD", "m", 1)
            .with_client_ref(Some("client-42".to_string()))
            .with_audited_request(
                Some(crate::effects::EffectClass::Production),
                Some(crate::identity::DevLoop::Outer),
            );
        let back: QueuedTask =
            serde_json::from_str(&serde_json::to_string(&task).unwrap()).unwrap();
        assert_eq!(back.client_ref.as_deref(), Some("client-42"));
        assert_eq!(
            back.requested_effect,
            Some(crate::effects::EffectClass::Production)
        );
        assert_eq!(back.dev_loop, Some(crate::identity::DevLoop::Outer));
    }

    #[test]
    fn readiness_follows_not_before() {
        let now = Utc::now();
        let ready = QueuedTask::new("d", PathBuf::from("/r"), "HEAD", "m", 1);
        assert!(ready.is_ready(now));
        let parked = ready
            .clone()
            .with_not_before(Some(now + chrono::Duration::seconds(1)));
        assert!(!parked.is_ready(now));
        assert!(parked.is_ready(now + chrono::Duration::seconds(1)));
    }

    #[test]
    fn serde_round_trip_defaults_optional_fields() {
        let json = r#"{"id":"abc","description":"d","repo_path":"/r","branch":"HEAD","model":"m","max_iterations":1,"submitted_at":"2026-01-01T00:00:00Z","seq":7}"#;
        let task: QueuedTask = serde_json::from_str(json).unwrap();
        assert_eq!(task.seq, 7);
        assert!(task.not_before.is_none());
        assert!(task.identity_hint.is_none());
        assert!(task.origin.is_none());
        assert!(task.client_ref.is_none());
        assert!(task.requested_effect.is_none());
        assert!(task.dev_loop.is_none());
        let back: QueuedTask =
            serde_json::from_str(&serde_json::to_string(&task).unwrap()).unwrap();
        assert_eq!(back, task);
    }
}
