use super::{
    LaunchTarget, QueueMetrics, QueueStore, QueueStoreError, QueuedTask, SchedulingPolicy,
    Selection, Side, SlotState, TaskQueue,
};
use crate::leases::{Clock, SystemClock};
use crate::task::TaskId;
use jiff::Timestamp;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;

/// Boxed future run for a dispatched task.
pub type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Turns a queued entry into the work that occupies its slot.
///
/// The dispatcher spawns the returned future and releases the slot when it
/// resolves or is aborted, so the launcher only has to run the task and
/// record its outcome.
pub trait Launcher: Send + Sync + 'static {
    /// Build the future that runs `task`. `side` is the cursor that selected
    /// it, for logging.
    fn launch(&self, task: &QueuedTask, side: Side) -> BoxFuture;
}

/// What [`Dispatcher::cancel`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The entry was still queued and has been removed.
    Queued(Box<QueuedTask>),
    /// The task was running; it has been aborted and its slot released.
    Running,
    /// Neither queued nor running.
    NotFound,
}

struct RunningSlot {
    side: Side,
    repo: PathBuf,
    launch: LaunchTarget,
    identity: Option<String>,
    abort: AbortHandle,
}

impl RunningSlot {
    fn new(side: Side, task: &QueuedTask, abort: AbortHandle) -> Self {
        Self {
            side,
            repo: task.repo_path.clone(),
            launch: task.launch,
            identity: task.identity_hint.clone(),
            abort,
        }
    }
}

struct State {
    queue: TaskQueue,
    slots: SlotState,
    running: HashMap<TaskId, RunningSlot>,
    caps: HashMap<TaskId, usize>,
    held: HashSet<TaskId>,
    wake: Option<(Timestamp, AbortHandle)>,
}

/// Owns the queue, the slots and the policy, and starts work as slots free.
///
/// Every state change that can free a slot (a launched future resolving, a
/// cancellation) runs the policy again, and parked entries arm a timer so
/// they are considered as soon as their `not_before` passes.
///
/// ```
/// use nanna::scheduler::{
///     BoxFuture, Dispatcher, HybridPolicy, InMemoryQueueStore, Launcher, QueuedTask, Side,
/// };
/// use std::path::PathBuf;
///
/// struct Instant;
/// impl Launcher for Instant {
///     fn launch(&self, _task: &QueuedTask, _side: Side) -> BoxFuture {
///         Box::pin(async {})
///     }
/// }
///
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let dispatcher = Dispatcher::open(
///     Instant,
///     Box::new(HybridPolicy::default()),
///     Box::new(InMemoryQueueStore::default()),
///     1,
/// )
/// .unwrap();
/// let task = QueuedTask::new("t", PathBuf::from("/r"), "HEAD", "m", 1);
/// dispatcher.enqueue(task).await.unwrap();
/// # });
/// ```
pub struct Dispatcher<L: Launcher> {
    launcher: L,
    policy: Box<dyn SchedulingPolicy>,
    store: Box<dyn QueueStore>,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    dispatched_newest: AtomicU64,
    dispatched_oldest: AtomicU64,
}

fn split_persisted(entries: Vec<QueuedTask>) -> (Vec<QueuedTask>, Vec<QueuedTask>) {
    entries.into_iter().partition(|t| t.launch.persisted())
}

impl<L: Launcher> Dispatcher<L> {
    /// Build a dispatcher whose queue is reloaded from `store`. Nothing is
    /// dispatched until [`dispatch`](Self::dispatch) or
    /// [`enqueue`](Self::enqueue) is called.
    pub fn open(
        launcher: L,
        policy: Box<dyn SchedulingPolicy>,
        store: Box<dyn QueueStore>,
        max_concurrent: usize,
    ) -> Result<Arc<Self>, QueueStoreError> {
        let clock = Arc::new(SystemClock);
        Self::open_with_clock(launcher, policy, store, max_concurrent, clock)
    }

    /// Like [`open`](Self::open) but reads time and sleeps through `clock`,
    /// so parking and wake-ups can be driven without wall-clock waits.
    pub fn open_with_clock(
        launcher: L,
        policy: Box<dyn SchedulingPolicy>,
        store: Box<dyn QueueStore>,
        max_concurrent: usize,
        clock: Arc<dyn Clock>,
    ) -> Result<Arc<Self>, QueueStoreError> {
        let (kept, forged) = split_persisted(store.load()?);
        for task in &forged {
            tracing::error!(task_id = %task.id, "Dropping a stored queue entry whose launch target is never persisted");
            if let Err(e) = store.remove(&task.id) {
                tracing::error!(task_id = %task.id, error = %e, "Failed to remove a forged queue entry");
            }
        }
        let queue = TaskQueue::from_entries(kept);
        Ok(Arc::new(Self {
            launcher,
            policy,
            store,
            clock,
            state: Mutex::new(State {
                queue,
                slots: SlotState::new(max_concurrent),
                running: HashMap::new(),
                caps: HashMap::new(),
                held: HashSet::new(),
                wake: None,
            }),
            dispatched_newest: AtomicU64::new(0),
            dispatched_oldest: AtomicU64::new(0),
        }))
    }

    /// Snapshot of the queued entries, oldest first.
    pub async fn queued(&self) -> Vec<QueuedTask> {
        self.state.lock().await.queue.entries().to_vec()
    }

    /// Whether `id` currently occupies a slot.
    pub async fn is_running(&self, id: &TaskId) -> bool {
        self.state.lock().await.running.contains_key(id)
    }

    /// Whether `id` is waiting in the queue.
    pub async fn is_queued(&self, id: &TaskId) -> bool {
        self.state.lock().await.queue.contains(id)
    }

    /// Current backlog metrics.
    pub async fn metrics(&self, now: Timestamp) -> QueueMetrics {
        let state = self.state.lock().await;
        QueueMetrics::from_queue(
            &state.queue,
            state.slots.running(),
            self.dispatched_newest.load(Ordering::Relaxed),
            self.dispatched_oldest.load(Ordering::Relaxed),
            now,
        )
    }

    /// Run `id` only while fewer than `cap` tasks of its identity are running. The first
    /// cap given for an entry stands.
    pub async fn limit_identity(&self, id: &TaskId, cap: usize) {
        self.state
            .lock()
            .await
            .caps
            .entry(id.clone())
            .or_insert(cap);
    }

    /// Keep every entry queued now from being dispatched until [`admit`](Self::admit).
    pub async fn hold_queued(&self) {
        let mut state = self.state.lock().await;
        let queued: Vec<TaskId> = state.queue.entries().iter().map(|t| t.id.clone()).collect();
        state.held.extend(queued);
    }

    /// The held entries, oldest first.
    pub async fn held(&self) -> Vec<QueuedTask> {
        let state = self.state.lock().await;
        let held = |task: &&QueuedTask| state.held.contains(&task.id);
        state.queue.entries().iter().filter(held).cloned().collect()
    }

    /// Release the hold on `id`, if it has one, and dispatch what may start.
    pub async fn admit(self: &Arc<Self>, id: &TaskId) {
        let released = self.state.lock().await.held.remove(id);
        if released {
            self.dispatch().await;
        }
    }

    /// Persist and queue `task`, then dispatch whatever may start. Returns
    /// the stored entry with its sequence number assigned. An entry whose
    /// launch target is not persisted is queued in memory only.
    pub async fn enqueue(
        self: &Arc<Self>,
        task: QueuedTask,
    ) -> Result<QueuedTask, QueueStoreError> {
        let mut state = self.state.lock().await;
        let stored = state.queue.push(task);
        if stored.launch.persisted() {
            if let Err(e) = self.store.insert(&stored) {
                state.queue.remove(&stored.id);
                return Err(e);
            }
        }
        drop(state);
        self.dispatch().await;
        Ok(stored)
    }

    /// Queue `task` in memory only and dispatch whatever may start. The entry is never written to
    /// the store, so a restart cannot restore it and releasing or cancelling it leaves the store
    /// untouched. It cannot fail, because nothing is persisted.
    pub async fn enqueue_ephemeral(self: &Arc<Self>, task: QueuedTask) {
        self.state.lock().await.queue.push(task);
        self.dispatch().await;
    }

    /// Run the policy until no further entry may start, and arm the wake
    /// timer for the earliest parked entry.
    pub fn dispatch(self: &Arc<Self>) -> BoxFuture {
        let this = Arc::clone(self);
        Box::pin(async move { this.dispatch_now().await })
    }

    async fn dispatch_now(self: &Arc<Self>) {
        let now = self.clock.now();
        let mut state = self.state.lock().await;
        while let Some((index, selection)) = self.next_eligible(&state, now) {
            let task = state.queue.remove_at(index);
            let side = selection.side;
            let future = self.launcher.launch(&task, side);
            let this = Arc::clone(self);
            let id = task.id.clone();
            let handle = tokio::spawn(async move {
                future.await;
                this.release(&id).await;
            });
            state.slots.occupy(side, &task.repo_path);
            let slot = RunningSlot::new(side, &task, handle.abort_handle());
            state.running.insert(task.id.clone(), slot);
            match side {
                Side::Newest => self.dispatched_newest.fetch_add(1, Ordering::Relaxed),
                Side::Oldest => self.dispatched_oldest.fetch_add(1, Ordering::Relaxed),
            };
            tracing::info!(task_id = %task.id, side = side.label(), "Dispatched queued task");
        }
        if let Some(wake_at) = state.queue.next_wake(now) {
            let sooner = state.wake.as_ref().is_none_or(|(at, _)| wake_at < *at);
            if sooner {
                if let Some((_, previous)) = state.wake.take() {
                    previous.abort();
                }
                let this = Arc::clone(self);
                let delay = wake_at.duration_since(now);
                let handle = tokio::spawn(async move {
                    let clock = Arc::clone(&this.clock);
                    clock.sleep(delay).await;
                    this.state.lock().await.wake = None;
                    this.dispatch().await;
                });
                state.wake = Some((wake_at, handle.abort_handle()));
            }
        }
    }

    fn next_eligible(&self, state: &State, now: Timestamp) -> Option<(usize, Selection)> {
        let entries = state.queue.entries();
        let may_run = |task: &QueuedTask| {
            let same = |slot: &&RunningSlot| slot.identity == task.identity_hint;
            let under_cap = state
                .caps
                .get(&task.id)
                .is_none_or(|cap| state.running.values().filter(same).count() < *cap);
            under_cap && !state.held.contains(&task.id)
        };
        let eligible: Vec<QueuedTask> = entries.iter().filter(|t| may_run(t)).cloned().collect();
        let selection = self.policy.next(&eligible, &state.slots, now)?;
        let chosen = &eligible[selection.index].id;
        let index = entries.iter().position(|t| &t.id == chosen)?;
        Some((index, selection))
    }

    /// Free the slot held by `id` (if any), forget it in the store, and
    /// dispatch the next entry.
    pub async fn release(self: &Arc<Self>, id: &TaskId) {
        if let Some(slot) = self.take_running(id).await {
            if let Err(e) = self.forget_entry(id, slot.launch) {
                tracing::error!(task_id = %id, error = %e, "Failed to remove finished task from queue store");
            }
            self.dispatch().await;
        }
    }

    fn forget_entry(&self, id: &TaskId, launch: LaunchTarget) -> Result<(), QueueStoreError> {
        if launch.persisted() {
            self.store.remove(id)
        } else {
            Ok(())
        }
    }

    async fn take_running(&self, id: &TaskId) -> Option<RunningSlot> {
        let mut state = self.state.lock().await;
        let slot = state.running.remove(id)?;
        state.caps.remove(id);
        state.slots.release(slot.side, &slot.repo);
        Some(slot)
    }

    pub fn forget(&self, id: &TaskId) -> Result<(), QueueStoreError> {
        self.store.remove(id)
    }

    pub async fn withhold(&self, id: &TaskId) -> bool {
        self.remove_queued(id).await.is_some()
    }

    async fn remove_queued(&self, id: &TaskId) -> Option<QueuedTask> {
        let mut state = self.state.lock().await;
        let removed = state.queue.remove(id)?;
        state.caps.remove(id);
        state.held.remove(id);
        Some(removed)
    }

    /// Remove `id` from the queue, or abort it if running.
    pub async fn cancel(self: &Arc<Self>, id: &TaskId) -> Result<CancelOutcome, QueueStoreError> {
        let queued = self.remove_queued(id).await;
        let (outcome, launch) = match queued {
            Some(task) => {
                let launch = task.launch;
                (CancelOutcome::Queued(Box::new(task)), launch)
            }
            None => match self.take_running(id).await {
                Some(slot) => {
                    slot.abort.abort();
                    (CancelOutcome::Running, slot.launch)
                }
                None => return Ok(CancelOutcome::NotFound),
            },
        };
        self.forget_entry(id, launch)?;
        if outcome == CancelOutcome::Running {
            self.dispatch().await;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::{HybridPolicy, InMemoryQueueStore};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::oneshot;

    #[derive(Default)]
    struct ManualLauncher {
        started: StdMutex<Vec<(TaskId, Side)>>,
        finishers: StdMutex<HashMap<TaskId, oneshot::Sender<()>>>,
    }

    impl ManualLauncher {
        fn started(&self) -> Vec<(TaskId, Side)> {
            self.started.lock().unwrap().clone()
        }

        fn finish(&self, id: &TaskId) {
            let tx = self.finishers.lock().unwrap().remove(id).unwrap();
            tx.send(()).unwrap();
        }
    }

    impl Launcher for Arc<ManualLauncher> {
        fn launch(&self, task: &QueuedTask, side: Side) -> BoxFuture {
            let (tx, rx) = oneshot::channel();
            self.finishers.lock().unwrap().insert(task.id.clone(), tx);
            self.started.lock().unwrap().push((task.id.clone(), side));
            Box::pin(async move {
                let _ = rx.await;
            })
        }
    }

    struct FailingStore;

    impl QueueStore for FailingStore {
        fn load(&self) -> Result<Vec<QueuedTask>, QueueStoreError> {
            Ok(vec![])
        }
        fn insert(&self, _task: &QueuedTask) -> Result<(), QueueStoreError> {
            Err(QueueStoreError::Rejected("insert".to_string()))
        }
        fn remove(&self, _id: &TaskId) -> Result<(), QueueStoreError> {
            Err(QueueStoreError::Rejected("remove".to_string()))
        }
    }

    struct RemoveFailsStore(InMemoryQueueStore);

    impl QueueStore for RemoveFailsStore {
        fn load(&self) -> Result<Vec<QueuedTask>, QueueStoreError> {
            self.0.load()
        }
        fn insert(&self, task: &QueuedTask) -> Result<(), QueueStoreError> {
            self.0.insert(task)
        }
        fn remove(&self, _id: &TaskId) -> Result<(), QueueStoreError> {
            Err(QueueStoreError::Rejected("remove".to_string()))
        }
    }

    fn task(repo: &str) -> QueuedTask {
        QueuedTask::new("t", PathBuf::from(repo), "HEAD", "m", 1)
    }

    const MAX_SLEEPS: usize = 64;

    struct PausedClock {
        origin_wall: Timestamp,
        origin: tokio::time::Instant,
        sleeps: std::sync::atomic::AtomicUsize,
    }

    impl PausedClock {
        fn start() -> Arc<Self> {
            Arc::new(Self {
                origin_wall: "2001-01-01T00:00:00Z".parse().unwrap(),
                origin: tokio::time::Instant::now(),
                sleeps: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn sleeps(&self) -> usize {
            self.sleeps.load(Ordering::SeqCst)
        }
    }

    impl Clock for PausedClock {
        fn now(&self) -> Timestamp {
            self.origin_wall + jiff::SignedDuration::try_from(self.origin.elapsed()).unwrap()
        }

        fn sleep(&self, duration: jiff::SignedDuration) -> crate::leases::SleepFuture<'_> {
            if self.sleeps.fetch_add(1, Ordering::SeqCst) >= MAX_SLEEPS {
                return Box::pin(std::future::pending());
            }
            Box::pin(tokio::time::sleep(
                std::time::Duration::try_from(duration).unwrap_or_default(),
            ))
        }
    }

    fn dispatcher_with_clock(
        max_concurrent: usize,
        store: Box<dyn QueueStore>,
        clock: Arc<dyn Clock>,
    ) -> (Arc<Dispatcher<Arc<ManualLauncher>>>, Arc<ManualLauncher>) {
        let launcher = Arc::new(ManualLauncher::default());
        let dispatcher = Dispatcher::open_with_clock(
            Arc::clone(&launcher),
            Box::new(HybridPolicy::default()),
            store,
            max_concurrent,
            clock,
        )
        .unwrap();
        (dispatcher, launcher)
    }

    fn dispatcher(
        max_concurrent: usize,
        store: Box<dyn QueueStore>,
    ) -> (Arc<Dispatcher<Arc<ManualLauncher>>>, Arc<ManualLauncher>) {
        dispatcher_with_clock(max_concurrent, store, Arc::new(SystemClock))
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        for _ in 0..200 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not met within 2s");
    }

    async fn wait_for_started(launcher: &ManualLauncher, count: usize) {
        wait_until(|| launcher.started().len() == count).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_capped_identity_waits_without_blocking_others() {
        let (dispatcher, launcher) = dispatcher(4, Box::new(InMemoryQueueStore::default()));
        let named = |name: &str| task("/r").with_identity_hint(Some(name.to_string()));
        let (first, second, other) = (named("a"), named("a"), named("b"));
        for entry in [&first, &second] {
            dispatcher.limit_identity(&entry.id, 1).await;
            dispatcher.limit_identity(&entry.id, 3).await;
        }
        for entry in [&first, &second, &other] {
            dispatcher.enqueue(entry.clone()).await.unwrap();
        }
        let ids = |started: Vec<(TaskId, Side)>| -> Vec<TaskId> {
            started.into_iter().map(|(id, _)| id).collect()
        };
        assert_eq!(
            ids(launcher.started()),
            [first.id.clone(), other.id.clone()]
        );
        launcher.finish(&first.id);
        wait_for_started(&launcher, 3).await;
        assert_eq!(launcher.started()[2].0, second.id);
    }

    #[tokio::test(start_paused = true)]
    async fn held_entries_wait_for_admission_while_new_ones_run() {
        let store = InMemoryQueueStore::default();
        let restored = task("/r");
        store.insert(&restored).unwrap();
        let (dispatcher, launcher) = dispatcher(4, Box::new(store.clone()));
        dispatcher.hold_queued().await;
        let fresh = dispatcher.enqueue(task("/r")).await.unwrap();
        assert_eq!(launcher.started().len(), 1);
        assert_eq!(launcher.started()[0].0, fresh.id);
        assert_eq!(dispatcher.held().await, vec![restored.clone()]);
        dispatcher.admit(&fresh.id).await;
        assert_eq!(launcher.started().len(), 1);
        dispatcher.admit(&restored.id).await;
        assert_eq!(launcher.started()[1].0, restored.id);
        assert!(dispatcher.held().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_held_entry_is_forgotten_and_never_runs() {
        let store = InMemoryQueueStore::default();
        let restored = task("/r");
        store.insert(&restored).unwrap();
        let (dispatcher, launcher) = dispatcher(4, Box::new(store.clone()));
        dispatcher.hold_queued().await;
        dispatcher.cancel(&restored.id).await.unwrap();
        dispatcher.admit(&restored.id).await;
        assert!(launcher.started().is_empty());
        assert!(store.load().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn queues_beyond_capacity_and_refills_same_side() {
        let store = InMemoryQueueStore::default();
        let (dispatcher, launcher) = dispatcher(2, Box::new(store.clone()));
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(dispatcher.enqueue(task("/r")).await.unwrap().id);
        }
        let started = launcher.started();
        assert_eq!(started.len(), 2);
        assert_eq!(started[0], (ids[0].clone(), Side::Oldest));
        assert_eq!(started[1], (ids[1].clone(), Side::Newest));
        assert_eq!(dispatcher.queued().await.len(), 2);
        assert!(dispatcher.is_running(&ids[0]).await);
        assert!(dispatcher.is_queued(&ids[2]).await);
        assert_eq!(store.load().unwrap().len(), 4);

        launcher.finish(&ids[1]);
        wait_for_started(&launcher, 3).await;
        assert_eq!(launcher.started()[2], (ids[3].clone(), Side::Newest));
        wait_until(|| store.load().unwrap().len() == 3).await;

        launcher.finish(&ids[0]);
        wait_for_started(&launcher, 4).await;
        assert_eq!(launcher.started()[3], (ids[2].clone(), Side::Oldest));

        let metrics = dispatcher.metrics(Timestamp::now()).await;
        assert_eq!(metrics.queued, 0);
        assert_eq!(metrics.running, 2);
        assert_eq!(metrics.dispatched_newest, 2);
        assert_eq!(metrics.dispatched_oldest, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn parked_entries_do_not_hold_slots_and_wake_later() {
        let clock = PausedClock::start();
        let (dispatcher, launcher) =
            dispatcher_with_clock(1, Box::new(InMemoryQueueStore::default()), clock.clone());
        let far = clock.now() + jiff::SignedDuration::from_hours(1);
        let soon = clock.now() + jiff::SignedDuration::from_millis(80);
        let parked_far = dispatcher
            .enqueue(task("/r").with_not_before(Some(far)))
            .await
            .unwrap();
        let parked_soon = dispatcher
            .enqueue(task("/r").with_not_before(Some(soon)))
            .await
            .unwrap();
        let ready = dispatcher.enqueue(task("/r")).await.unwrap();
        assert_eq!(launcher.started(), vec![(ready.id.clone(), Side::Newest)]);
        let metrics = dispatcher.metrics(clock.now()).await;
        assert_eq!(metrics.queued, 2);
        assert_eq!(metrics.parked, 2);
        assert_eq!(metrics.running, 1);

        launcher.finish(&ready.id);
        wait_for_started(&launcher, 2).await;
        assert_eq!(launcher.started()[1].0, parked_soon.id);
        assert!(dispatcher.is_queued(&parked_far.id).await);
        assert!(dispatcher.state.lock().await.wake.is_some());
        assert!(clock.sleeps() < MAX_SLEEPS);
    }

    #[tokio::test(start_paused = true)]
    async fn wake_fires_when_slot_is_already_free() {
        let clock = PausedClock::start();
        let (dispatcher, launcher) =
            dispatcher_with_clock(1, Box::new(InMemoryQueueStore::default()), clock.clone());
        let soon = clock.now() + jiff::SignedDuration::from_millis(50);
        let parked = dispatcher
            .enqueue(task("/r").with_not_before(Some(soon)))
            .await
            .unwrap();
        assert!(launcher.started().is_empty());
        wait_for_started(&launcher, 1).await;
        assert_eq!(launcher.started()[0].0, parked.id);
        assert!(dispatcher.state.lock().await.wake.is_none());
        assert!(clock.sleeps() < MAX_SLEEPS);
    }

    #[tokio::test(start_paused = true)]
    async fn parking_follows_the_injected_clock_not_wall_time() {
        let clock = PausedClock::start();
        let (dispatcher, launcher) =
            dispatcher_with_clock(1, Box::new(InMemoryQueueStore::default()), clock.clone());
        let soon = clock.now() + jiff::SignedDuration::from_millis(80);
        std::thread::sleep(Duration::from_millis(300));
        let parked = dispatcher
            .enqueue(task("/r").with_not_before(Some(soon)))
            .await
            .unwrap();
        assert!(launcher.started().is_empty());
        let metrics = dispatcher.metrics(clock.now()).await;
        assert_eq!((metrics.queued, metrics.parked, metrics.running), (1, 1, 0));

        let ready = dispatcher.enqueue(task("/r")).await.unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(launcher.started(), vec![(ready.id.clone(), Side::Newest)]);
        assert!(dispatcher.is_queued(&parked.id).await);

        launcher.finish(&ready.id);
        wait_for_started(&launcher, 2).await;
        assert_eq!(launcher.started()[1].0, parked.id);
        assert!(clock.sleeps() < MAX_SLEEPS);
    }

    #[tokio::test(start_paused = true)]
    async fn open_without_a_clock_parks_against_wall_time() {
        let launcher = Arc::new(ManualLauncher::default());
        let dispatcher = Dispatcher::open(
            Arc::clone(&launcher),
            Box::new(HybridPolicy::default()),
            Box::new(InMemoryQueueStore::default()),
            1,
        )
        .unwrap();
        let in_the_past = Timestamp::now() - jiff::SignedDuration::from_hours(1);
        let in_the_future = Timestamp::now() + jiff::SignedDuration::from_hours(1);
        let future = dispatcher
            .enqueue(task("/r").with_not_before(Some(in_the_future)))
            .await
            .unwrap();
        assert!(launcher.started().is_empty());
        let past = dispatcher
            .enqueue(task("/r").with_not_before(Some(in_the_past)))
            .await
            .unwrap();
        assert_eq!(launcher.started(), vec![(past.id.clone(), Side::Newest)]);
        assert!(dispatcher.is_queued(&future.id).await);
        assert!(dispatcher.state.lock().await.wake.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_queued_running_and_unknown() {
        let store = InMemoryQueueStore::default();
        let (dispatcher, launcher) = dispatcher(1, Box::new(store.clone()));
        let running = dispatcher.enqueue(task("/r")).await.unwrap();
        let queued = dispatcher.enqueue(task("/r")).await.unwrap();
        let next = dispatcher.enqueue(task("/r")).await.unwrap();

        assert_eq!(
            dispatcher.cancel(&queued.id).await.unwrap(),
            CancelOutcome::Queued(Box::new(queued.clone()))
        );
        assert_eq!(store.load().unwrap().len(), 2);
        assert_eq!(
            dispatcher.cancel(&queued.id).await.unwrap(),
            CancelOutcome::NotFound
        );

        assert_eq!(
            dispatcher.cancel(&running.id).await.unwrap(),
            CancelOutcome::Running
        );
        assert!(!dispatcher.is_running(&running.id).await);
        assert_eq!(launcher.started()[1].0, next.id);
        assert_eq!(store.load().unwrap().len(), 1);
        launcher.finish(&next.id);
        wait_until(|| store.load().unwrap().is_empty()).await;
    }

    #[tokio::test]
    async fn store_survives_rebuild() {
        let store = InMemoryQueueStore::default();
        let (first, _launcher) = dispatcher(0, Box::new(store.clone()));
        let a = first.enqueue(task("/a")).await.unwrap();
        let b = first.enqueue(task("/b")).await.unwrap();
        drop(first);
        let (second, launcher) = dispatcher(2, Box::new(store.clone()));
        assert_eq!(second.queued().await, vec![a.clone(), b.clone()]);
        assert!(launcher.started().is_empty());
        second.dispatch().await;
        assert_eq!(launcher.started().len(), 2);
        assert_eq!(second.queued().await.len(), 0);
    }

    #[tokio::test]
    async fn open_propagates_store_load_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.jsonl");
        std::fs::write(&path, "garbage\n").unwrap();
        let store = crate::scheduler::JsonlQueueStore::open(&path).unwrap();
        let result = Dispatcher::open(
            Arc::new(ManualLauncher::default()),
            Box::new(HybridPolicy::default()),
            Box::new(store),
            1,
        );
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn enqueue_failure_leaves_queue_unchanged() {
        let (dispatcher, launcher) = dispatcher(1, Box::new(FailingStore));
        let err = dispatcher.enqueue(task("/r")).await.unwrap_err();
        assert!(matches!(err, QueueStoreError::Rejected(_)));
        assert!(dispatcher.queued().await.is_empty());
        assert!(launcher.started().is_empty());
        assert_eq!(
            dispatcher.cancel(&TaskId("x".to_string())).await.unwrap(),
            CancelOutcome::NotFound
        );
    }

    #[tokio::test(start_paused = true)]
    async fn release_logs_store_failures_and_still_dispatches() {
        let (dispatcher, launcher) =
            dispatcher(1, Box::new(RemoveFailsStore(InMemoryQueueStore::default())));
        let first = dispatcher.enqueue(task("/r")).await.unwrap();
        let second = dispatcher.enqueue(task("/r")).await.unwrap();
        launcher.finish(&first.id);
        wait_for_started(&launcher, 2).await;
        assert_eq!(launcher.started()[1].0, second.id);
        assert!(dispatcher.cancel(&second.id).await.is_err());
        dispatcher.release(&second.id).await;
        assert!(!dispatcher.is_running(&second.id).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_librarian_entry_is_queued_and_launched_without_touching_the_store() {
        let store = InMemoryQueueStore::default();
        let (dispatcher, launcher) = dispatcher(1, Box::new(store.clone()));
        let librarian = task("").with_launch(crate::scheduler::LaunchTarget::Librarian);
        let repo = task("/r");
        let librarian = dispatcher.enqueue(librarian).await.unwrap();
        wait_for_started(&launcher, 1).await;
        assert!(store.load().unwrap().is_empty());
        let repo = dispatcher.enqueue(repo).await.unwrap();
        assert_eq!(store.load().unwrap().len(), 1);
        launcher.finish(&librarian.id);
        wait_for_started(&launcher, 2).await;
        assert_eq!(launcher.started()[1].0, repo.id);
        assert_eq!(store.load().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn open_drops_a_stored_librarian_entry_and_keeps_the_repo_entries() {
        let store = InMemoryQueueStore::default();
        let librarian = task("").with_launch(crate::scheduler::LaunchTarget::Librarian);
        let repo = task("/r");
        store.insert(&librarian).unwrap();
        store.insert(&repo).unwrap();
        let (dispatcher, launcher) = dispatcher(0, Box::new(store.clone()));
        let queued = dispatcher.queued().await;
        assert_eq!(
            queued.iter().map(|t| &t.id).collect::<Vec<_>>(),
            vec![&repo.id]
        );
        assert_eq!(store.load().unwrap(), vec![repo]);
        assert!(launcher.started().is_empty());
    }

    #[tokio::test]
    async fn open_still_drops_a_stored_librarian_entry_when_the_store_cannot_remove_it() {
        let inner = InMemoryQueueStore::default();
        let librarian = task("").with_launch(crate::scheduler::LaunchTarget::Librarian);
        let repo = task("/r");
        inner.insert(&librarian).unwrap();
        inner.insert(&repo).unwrap();
        let (dispatcher, launcher) = dispatcher(0, Box::new(RemoveFailsStore(inner)));
        let queued = dispatcher.queued().await;
        let ids: Vec<&TaskId> = queued.iter().map(|t| &t.id).collect();
        assert_eq!(ids, vec![&repo.id]);
        assert!(launcher.started().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ephemeral_entry_runs_and_cancels_without_a_single_store_call() {
        let (dispatcher, launcher) =
            dispatcher(1, Box::new(RemoveFailsStore(InMemoryQueueStore::default())));
        let librarian = task("").with_launch(crate::scheduler::LaunchTarget::Librarian);
        let running = librarian.id.clone();
        dispatcher.enqueue_ephemeral(librarian).await;
        wait_for_started(&launcher, 1).await;
        let waiting = task("").with_launch(crate::scheduler::LaunchTarget::Librarian);
        let queued = waiting.id.clone();
        dispatcher.enqueue_ephemeral(waiting).await;
        assert!(dispatcher.is_queued(&queued).await);
        assert!(matches!(
            dispatcher.cancel(&queued).await,
            Ok(CancelOutcome::Queued(_))
        ));
        assert_eq!(
            dispatcher.cancel(&running).await.unwrap(),
            CancelOutcome::Running
        );
        assert!(!dispatcher.is_running(&running).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_repo_entry_still_reaches_the_store_on_release_and_cancel() {
        let store = RemoveFailsStore(InMemoryQueueStore::default());
        let (dispatcher, _launcher) = dispatcher(1, Box::new(store));
        let running = dispatcher.enqueue(task("/r")).await.unwrap();
        let queued = dispatcher.enqueue(task("/r")).await.unwrap();
        assert!(dispatcher.cancel(&queued.id).await.is_err());
        assert!(dispatcher.cancel(&running.id).await.is_err());
    }
}
