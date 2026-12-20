use super::{acquire_all, Lease, LeaseError, LeaseName, LeaseStore};
use jiff::{SignedDuration, Timestamp};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Future returned by [`Clock::sleep`].
pub type SleepFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Source of time for [`wait_for`], so tests can run contention scenarios
/// without real sleeps.
pub trait Clock: Send + Sync {
    /// Current instant.
    fn now(&self) -> Timestamp;
    /// Resolve once `duration` has passed.
    fn sleep(&self, duration: SignedDuration) -> SleepFuture<'_>;
}

/// Wall-clock time and real sleeps.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    fn sleep(&self, duration: SignedDuration) -> SleepFuture<'_> {
        let delay = std::time::Duration::try_from(duration).unwrap_or_default();
        Box::pin(tokio::time::sleep(delay))
    }
}

/// Clock that only moves when asked: [`sleep`](Clock::sleep) advances it by
/// the requested duration and yields once so other tasks make progress.
/// Clones share the same instant.
///
/// ```
/// use jiff::{SignedDuration, Timestamp};
/// use nanna::leases::{Clock, SimulatedClock};
///
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let t0 = "2026-09-24T12:00:00Z".parse::<Timestamp>().unwrap();
/// let clock = SimulatedClock::new(t0);
/// clock.sleep(SignedDuration::from_secs(30)).await;
/// assert_eq!(clock.now(), t0 + SignedDuration::from_secs(30));
/// assert_eq!(clock.sleeps(), vec![SignedDuration::from_secs(30)]);
/// # });
/// ```
#[derive(Debug, Clone)]
pub struct SimulatedClock {
    now: Arc<Mutex<Timestamp>>,
    sleeps: Arc<Mutex<Vec<SignedDuration>>>,
}

impl SimulatedClock {
    /// A clock reading `start`.
    pub fn new(start: Timestamp) -> Self {
        Self {
            now: Arc::new(Mutex::new(start)),
            sleeps: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Move the clock forward by `duration`.
    pub fn advance(&self, duration: SignedDuration) {
        *self.now.lock().unwrap() += duration;
    }

    /// Every duration passed to [`sleep`](Clock::sleep), in order.
    pub fn sleeps(&self) -> Vec<SignedDuration> {
        self.sleeps.lock().unwrap().clone()
    }
}

impl Clock for SimulatedClock {
    fn now(&self) -> Timestamp {
        *self.now.lock().unwrap()
    }

    fn sleep(&self, duration: SignedDuration) -> SleepFuture<'_> {
        self.sleeps.lock().unwrap().push(duration);
        self.advance(duration);
        Box::pin(tokio::task::yield_now())
    }
}

/// Exponential backoff between acquisition attempts: each wait doubles the
/// previous one up to `max`.
///
/// ```
/// use jiff::SignedDuration;
/// use nanna::leases::Backoff;
///
/// let backoff = Backoff::default();
/// assert_eq!(backoff.initial, SignedDuration::from_millis(100));
/// assert_eq!(backoff.next(SignedDuration::from_secs(4)), SignedDuration::from_secs(5));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// First wait after a refusal.
    pub initial: SignedDuration,
    /// Longest wait between attempts.
    pub max: SignedDuration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: SignedDuration::from_millis(100),
            max: SignedDuration::from_secs(5),
        }
    }
}

impl Backoff {
    /// The wait that follows `current`.
    pub fn next(&self, current: SignedDuration) -> SignedDuration {
        (current * 2).min(self.max)
    }
}

/// How [`wait_for`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    /// Every requested lease is held.
    Acquired(Vec<Lease>),
    /// The deadline passed while `blocked_on` was held by `held_by`; the
    /// caller should park until `until`, when that lease lapses at the
    /// latest, and try again.
    Parked {
        until: Timestamp,
        blocked_on: LeaseName,
        held_by: String,
    },
}

/// Acquire `names` for `holder`, retrying with `backoff` until `deadline`.
///
/// Each attempt is an [`acquire_all`], so no partial set is ever held while
/// waiting. A refusal after the deadline returns [`WaitOutcome::Parked`]
/// rather than an error so the scheduler can park the task instead of
/// failing it; every other error is returned as is. Waits never overshoot
/// the deadline or the blocking lease's expiry.
///
/// ```
/// use jiff::{SignedDuration, Timestamp};
/// use nanna::leases::{wait_for, Backoff, Clock, InMemoryLeaseStore, LeaseName, LeaseStore, SimulatedClock, WaitOutcome};
///
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let store = InMemoryLeaseStore::default();
/// let t0 = "2026-09-24T12:00:00Z".parse::<Timestamp>().unwrap();
/// let clock = SimulatedClock::new(t0);
/// let prod = LeaseName::deploy("example/repo", "prod");
/// let other = store.acquire(&prod, "task-a", SignedDuration::from_hours(1), t0).unwrap();
///
/// let outcome = wait_for(&store, &[prod.clone()], "task-b", SignedDuration::from_hours(1), t0 + SignedDuration::from_secs(3), &clock, Backoff::default()).await.unwrap();
/// assert_eq!(outcome, WaitOutcome::Parked { until: other.until, blocked_on: prod.clone(), held_by: "task-a".into() });
/// assert_eq!(clock.now(), t0 + SignedDuration::from_secs(3));
///
/// store.release(&other).unwrap();
/// let outcome = wait_for(&store, &[prod.clone()], "task-b", SignedDuration::from_hours(1), clock.now(), &clock, Backoff::default()).await.unwrap();
/// assert!(matches!(outcome, WaitOutcome::Acquired(leases) if leases[0].holder == "task-b"));
/// # });
/// ```
pub async fn wait_for(
    store: &dyn LeaseStore,
    names: &[LeaseName],
    holder: &str,
    ttl: SignedDuration,
    deadline: Timestamp,
    clock: &dyn Clock,
    backoff: Backoff,
) -> Result<WaitOutcome, LeaseError> {
    let mut delay = backoff.initial;
    loop {
        let now = clock.now();
        let (name, by, until) = match acquire_all(store, names, holder, ttl, now) {
            Ok(leases) => return Ok(WaitOutcome::Acquired(leases)),
            Err(LeaseError::Held { name, by, until }) => (name, by, until),
            Err(e) => return Err(e),
        };
        if now >= deadline {
            tracing::warn!(holder, lease = %name, held_by = %by, until = %until, "Lease wait deadline passed; parking");
            return Ok(WaitOutcome::Parked {
                until,
                blocked_on: name,
                held_by: by,
            });
        }
        let wait = delay
            .min(until.duration_since(now))
            .min(deadline.duration_since(now));
        clock.sleep(wait).await;
        delay = backoff.next(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::leases::InMemoryLeaseStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn t0() -> Timestamp {
        "2026-09-24T12:00:00Z".parse::<Timestamp>().unwrap()
    }

    fn prod() -> LeaseName {
        LeaseName::deploy("example/repo", "prod")
    }

    fn fast() -> Backoff {
        Backoff {
            initial: SignedDuration::from_millis(100),
            max: SignedDuration::from_secs(1),
        }
    }

    #[tokio::test]
    async fn acquires_immediately_when_free() {
        let store = InMemoryLeaseStore::default();
        let clock = SimulatedClock::new(t0());
        let names = [LeaseName::branch("r", "main"), prod()];
        let outcome = wait_for(
            &store,
            &names,
            "h",
            SignedDuration::from_hours(1),
            t0(),
            &clock,
            fast(),
        )
        .await
        .unwrap();
        match outcome {
            WaitOutcome::Acquired(leases) => assert_eq!(leases.len(), 2),
            other => panic!("unexpected {other:?}"),
        }
        assert!(clock.sleeps().is_empty());
    }

    #[tokio::test]
    async fn backs_off_until_the_blocking_lease_lapses() {
        let store = InMemoryLeaseStore::default();
        let clock = SimulatedClock::new(t0());
        let held_until = t0() + SignedDuration::from_millis(1_500);
        store
            .acquire(&prod(), "other", SignedDuration::from_millis(1_500), t0())
            .unwrap();
        let deadline = t0() + SignedDuration::from_hours(1);
        let outcome = wait_for(
            &store,
            &[prod()],
            "h",
            SignedDuration::from_hours(1),
            deadline,
            &clock,
            fast(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, WaitOutcome::Acquired(ref l) if l[0].holder == "h"));
        assert_eq!(
            clock.sleeps(),
            vec![
                SignedDuration::from_millis(100),
                SignedDuration::from_millis(200),
                SignedDuration::from_millis(400),
                SignedDuration::from_millis(800),
            ]
        );
        assert_eq!(clock.now(), held_until);
    }

    #[tokio::test]
    async fn parks_when_the_deadline_passes() {
        let store = InMemoryLeaseStore::default();
        let clock = SimulatedClock::new(t0());
        let other = store
            .acquire(&prod(), "other", SignedDuration::from_hours(1), t0())
            .unwrap();
        let deadline = t0() + SignedDuration::from_millis(250);
        let outcome = wait_for(
            &store,
            &[prod()],
            "h",
            SignedDuration::from_hours(1),
            deadline,
            &clock,
            fast(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            WaitOutcome::Parked {
                until: other.until,
                blocked_on: prod(),
                held_by: "other".to_string()
            }
        );
        assert_eq!(
            clock.sleeps(),
            vec![
                SignedDuration::from_millis(100),
                SignedDuration::from_millis(150)
            ]
        );
        assert_eq!(clock.now(), deadline);
        assert_eq!(store.snapshot().unwrap(), vec![other]);
    }

    #[tokio::test]
    async fn other_errors_propagate_without_waiting() {
        let store = InMemoryLeaseStore::default();
        let clock = SimulatedClock::new(t0());
        let err = wait_for(
            &store,
            &[prod()],
            "h",
            SignedDuration::ZERO,
            t0(),
            &clock,
            fast(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, LeaseError::NonPositiveTtl(SignedDuration::ZERO));
        assert!(clock.sleeps().is_empty());
    }

    #[tokio::test]
    async fn system_clock_reads_wall_time_and_sleeps() {
        let clock = SystemClock;
        let before = Timestamp::now();
        clock.sleep(SignedDuration::from_millis(1)).await;
        assert!(clock.now() >= before + SignedDuration::from_millis(1));
        clock.sleep(SignedDuration::from_secs(-1)).await;
        assert_eq!(
            Backoff::default().next(SignedDuration::from_secs(10)),
            SignedDuration::from_secs(5)
        );
    }

    struct Interval {
        holder: String,
        acquired_at: Timestamp,
        released_at: Timestamp,
    }

    fn assert_serialised(mut intervals: Vec<Interval>, expected: usize) {
        assert_eq!(intervals.len(), expected);
        intervals.sort_by_key(|i| i.acquired_at);
        for pair in intervals.windows(2) {
            assert!(
                pair[1].acquired_at >= pair[0].released_at,
                "{} acquired at {} before {} released at {}",
                pair[1].holder,
                pair[1].acquired_at,
                pair[0].holder,
                pair[0].released_at
            );
        }
    }

    async fn contend(
        store: Arc<dyn LeaseStore>,
        clock: Arc<dyn Clock>,
        holder: String,
        deadline: Timestamp,
        backoff: Backoff,
        inside: Arc<AtomicUsize>,
    ) -> Interval {
        let outcome = wait_for(
            &*store,
            &[prod()],
            &holder,
            SignedDuration::from_hours(1),
            deadline,
            &*clock,
            backoff,
        )
        .await
        .unwrap();
        let WaitOutcome::Acquired(leases) = outcome else {
            panic!("{holder} was parked");
        };
        let acquired_at = clock.now();
        assert_eq!(
            inside.fetch_add(1, Ordering::SeqCst),
            0,
            "two holders inside"
        );
        clock.sleep(SignedDuration::from_millis(1)).await;
        assert_eq!(inside.fetch_sub(1, Ordering::SeqCst), 1);
        let released_at = clock.now();
        store.release(&leases[0]).unwrap();
        Interval {
            holder,
            acquired_at,
            released_at,
        }
    }

    #[tokio::test]
    async fn fifty_contenders_serialise_under_a_simulated_clock() {
        let store: Arc<dyn LeaseStore> = Arc::new(InMemoryLeaseStore::default());
        let clock = SimulatedClock::new(t0());
        let inside = Arc::new(AtomicUsize::new(0));
        let deadline = t0() + SignedDuration::from_hours(24);
        let mut handles = Vec::new();
        for n in 0..50 {
            let shared: Arc<dyn Clock> = Arc::new(clock.clone());
            handles.push(tokio::spawn(contend(
                Arc::clone(&store),
                shared,
                format!("task-{n}"),
                deadline,
                fast(),
                Arc::clone(&inside),
            )));
        }
        let mut intervals = Vec::new();
        for handle in handles {
            intervals.push(handle.await.unwrap());
        }
        assert_serialised(intervals, 50);
        assert!(clock.now() < deadline);
        assert!(store.snapshot().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fifty_real_tasks_serialise_on_the_system_clock() {
        let store: Arc<dyn LeaseStore> = Arc::new(InMemoryLeaseStore::default());
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let inside = Arc::new(AtomicUsize::new(0));
        let deadline = Timestamp::now() + SignedDuration::from_secs(60);
        let backoff = Backoff {
            initial: SignedDuration::from_millis(1),
            max: SignedDuration::from_millis(5),
        };
        let mut handles = Vec::new();
        for n in 0..50 {
            handles.push(tokio::spawn(contend(
                Arc::clone(&store),
                Arc::clone(&clock),
                format!("task-{n}"),
                deadline,
                backoff,
                Arc::clone(&inside),
            )));
        }
        let mut intervals = Vec::new();
        for handle in handles {
            intervals.push(handle.await.unwrap());
        }
        assert_serialised(intervals, 50);
        assert!(store.snapshot().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reversed_request_orders_never_deadlock() {
        let store: Arc<dyn LeaseStore> = Arc::new(InMemoryLeaseStore::default());
        let clock = SimulatedClock::new(t0());
        let deadline = t0() + SignedDuration::from_hours(1);
        let forward = [LeaseName::branch("r", "main"), prod()];
        let reversed = [prod(), LeaseName::branch("r", "main")];
        let mut handles = Vec::new();
        for (holder, names) in [("a", forward), ("b", reversed)] {
            let store = Arc::clone(&store);
            let clock = clock.clone();
            handles.push(tokio::spawn(async move {
                let outcome = wait_for(
                    &*store,
                    &names,
                    holder,
                    SignedDuration::from_hours(1),
                    deadline,
                    &clock,
                    fast(),
                )
                .await
                .unwrap();
                let WaitOutcome::Acquired(leases) = outcome else {
                    panic!("{holder} was parked");
                };
                let taken: Vec<LeaseName> = leases.iter().map(|l| l.name.clone()).collect();
                assert_eq!(taken, vec![prod(), LeaseName::branch("r", "main")]);
                clock.sleep(SignedDuration::from_secs(1)).await;
                store.release_all(holder).unwrap().len()
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.unwrap(), 2);
        }
        assert!(store.snapshot().unwrap().is_empty());
    }
}
