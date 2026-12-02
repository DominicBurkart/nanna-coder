use async_trait::async_trait;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccessError {
    #[error("the model is held by another user")]
    Busy,
    #[error("model access failed: {0}")]
    Unavailable(String),
}

pub trait ModelLease: Send {
    fn deadline(&self) -> Option<std::time::Instant> {
        None
    }

    fn expired(&self) -> bool {
        self.deadline()
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    }
}

#[async_trait]
pub trait ModelAccess: Send + Sync {
    async fn acquire(&self) -> Result<Box<dyn ModelLease>, AccessError>;
}

struct Free;

impl ModelLease for Free {}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAccess;

#[async_trait]
impl ModelAccess for NoopAccess {
    async fn acquire(&self) -> Result<Box<dyn ModelLease>, AccessError> {
        Ok(Box::new(Free))
    }
}

pub const GATE_FILE: &str = "model.gate.lock";
pub const MODEL_FILE: &str = "model.lock";
pub const LEASE_LIMIT: Duration = Duration::from_secs(3600);
pub const ACQUIRE_WAIT: Duration = Duration::from_secs(30);
pub const POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct LockDirAccess {
    dir: PathBuf,
    create: bool,
    limit: Duration,
    wait: Duration,
    poll: Duration,
}

impl LockDirAccess {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            create: false,
            limit: LEASE_LIMIT,
            wait: ACQUIRE_WAIT,
            poll: POLL,
        }
    }

    pub fn creating(mut self) -> Self {
        self.create = true;
        self
    }

    pub fn with_limit(mut self, limit: Duration) -> Self {
        self.limit = limit;
        self
    }

    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    pub fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

fn unavailable(error: impl std::fmt::Display) -> AccessError {
    AccessError::Unavailable(error.to_string())
}

fn classify(attempt: Result<(), fs4::TryLockError>) -> Result<(), AccessError> {
    match attempt {
        Ok(()) => Ok(()),
        Err(fs4::TryLockError::WouldBlock) => Err(AccessError::Busy),
        Err(fs4::TryLockError::Error(error)) => Err(unavailable(error)),
    }
}

struct Held {
    file: std::fs::File,
    deadline: Instant,
}

impl ModelLease for Held {
    fn deadline(&self) -> Option<Instant> {
        Some(self.deadline)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.file);
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn open_lock(path: &Path, create: bool) -> Result<std::fs::File, AccessError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY);
    if create {
        options.create(true).truncate(false).mode(0o600);
    }
    options.open(path).map_err(unavailable)
}

fn lock_within(
    file: &std::fs::File,
    until: Instant,
    poll: Duration,
    cancelled: &AtomicBool,
) -> Result<(), AccessError> {
    loop {
        match classify(fs4::FileExt::try_lock(file)) {
            Err(AccessError::Busy) => {}
            settled => return settled,
        }
        let now = Instant::now();
        if cancelled.load(Ordering::Relaxed) || now >= until {
            return Err(AccessError::Busy);
        }
        std::thread::sleep(poll.min(until - now));
    }
}

impl LockDirAccess {
    fn take(&self, cancelled: &AtomicBool) -> Result<Held, AccessError> {
        let until = Instant::now() + self.wait;
        if self.create {
            std::fs::create_dir_all(&self.dir).map_err(unavailable)?;
        }
        let gate = open_lock(&self.dir.join(GATE_FILE), self.create)?;
        lock_within(&gate, until, self.poll, cancelled)?;
        let model = open_lock(&self.dir.join(MODEL_FILE), self.create)?;
        lock_within(&model, until, self.poll, cancelled)?;
        let _ = fs4::FileExt::unlock(&gate);
        Ok(Held {
            file: model,
            deadline: Instant::now() + self.limit,
        })
    }
}

#[async_trait]
impl ModelAccess for LockDirAccess {
    async fn acquire(&self) -> Result<Box<dyn ModelLease>, AccessError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(Arc::clone(&cancelled));
        let this = self.clone();
        let held = tokio::task::spawn_blocking(move || this.take(&cancelled))
            .await
            .map_err(unavailable)??;
        Ok(Box::new(held))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::MetadataExt;

    pub(crate) struct Scripted(pub std::sync::Mutex<Vec<Result<(), AccessError>>>);

    #[async_trait]
    impl ModelAccess for Scripted {
        async fn acquire(&self) -> Result<Box<dyn ModelLease>, AccessError> {
            let next = {
                let mut script = self.0.lock().unwrap();
                if script.is_empty() {
                    Ok(())
                } else {
                    script.remove(0)
                }
            };
            next.map(|()| Box::new(Free) as Box<dyn ModelLease>)
        }
    }

    fn pilot_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(GATE_FILE), "gate-owner").unwrap();
        std::fs::write(dir.path().join(MODEL_FILE), "model-owner").unwrap();
        dir
    }

    fn open(dir: &Path, name: &str) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join(name))
            .unwrap()
    }

    fn free(dir: &Path, name: &str) -> bool {
        let file = open(dir, name);
        let granted = file.try_lock().is_ok();
        if granted {
            file.unlock().unwrap();
        }
        granted
    }

    fn quick(dir: &Path) -> LockDirAccess {
        LockDirAccess::new(dir)
            .with_wait(Duration::from_millis(250))
            .with_poll(Duration::from_millis(5))
    }

    fn identity_of(dir: &Path) -> Vec<(u64, u64, u64)> {
        [GATE_FILE, MODEL_FILE]
            .iter()
            .map(|name| {
                let meta = std::fs::metadata(dir.join(name)).unwrap();
                (meta.ino(), meta.dev(), meta.len())
            })
            .collect()
    }

    #[tokio::test]
    async fn the_noop_access_always_grants() {
        let access = NoopAccess;
        assert!(access.acquire().await.is_ok());
        assert!(access.acquire().await.is_ok());
    }

    #[tokio::test]
    async fn a_grant_holds_model_lock_only_and_a_free_pair_is_taken_gate_first() {
        let dir = pilot_dir();
        let access = quick(dir.path());
        assert_eq!(access.dir(), dir.path());
        let lease = access.acquire().await.unwrap();
        assert!(free(dir.path(), GATE_FILE));
        assert!(!free(dir.path(), MODEL_FILE));
        assert!(!lease.expired());
        drop(lease);
        assert!(free(dir.path(), GATE_FILE));
        assert!(free(dir.path(), MODEL_FILE));
    }

    #[tokio::test]
    async fn a_held_gate_blocks_before_model_lock_is_touched_and_ends_busy_with_everything_free() {
        let dir = pilot_dir();
        let gate = open(dir.path(), GATE_FILE);
        gate.lock().unwrap();
        let outcome = quick(dir.path()).acquire().await;
        assert!(matches!(outcome, Err(AccessError::Busy)));
        assert!(free(dir.path(), MODEL_FILE));
        gate.unlock().unwrap();
        assert!(free(dir.path(), GATE_FILE));
    }

    #[tokio::test]
    async fn a_pilot_holding_model_lock_excludes_the_audit_while_the_gate_is_held_and_then_hands_over(
    ) {
        let dir = pilot_dir();
        let pilot = open(dir.path(), MODEL_FILE);
        pilot.lock().unwrap();
        let access = Arc::new(
            LockDirAccess::new(dir.path())
                .with_wait(Duration::from_secs(10))
                .with_poll(Duration::from_millis(5)),
        );
        let waiting = {
            let access = Arc::clone(&access);
            tokio::spawn(async move { access.acquire().await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!waiting.is_finished());
        assert!(!free(dir.path(), GATE_FILE));
        pilot.unlock().unwrap();
        let lease = waiting.await.unwrap().unwrap();
        assert!(free(dir.path(), GATE_FILE));
        assert!(!free(dir.path(), MODEL_FILE));
        drop(lease);
        assert!(free(dir.path(), MODEL_FILE));
    }

    #[tokio::test]
    async fn a_pilot_that_never_lets_go_ends_busy_and_gives_the_gate_back() {
        let dir = pilot_dir();
        let pilot = open(dir.path(), MODEL_FILE);
        pilot.lock().unwrap();
        let outcome = quick(dir.path()).acquire().await;
        assert!(matches!(outcome, Err(AccessError::Busy)));
        assert!(free(dir.path(), GATE_FILE));
        assert!(!free(dir.path(), MODEL_FILE));
    }

    #[tokio::test]
    async fn dropping_the_waiting_acquire_stops_the_polling_and_frees_the_gate() {
        let dir = pilot_dir();
        let pilot = open(dir.path(), MODEL_FILE);
        pilot.lock().unwrap();
        let access = Arc::new(
            LockDirAccess::new(dir.path())
                .with_wait(Duration::from_secs(60))
                .with_poll(Duration::from_millis(5)),
        );
        let waiting = {
            let access = Arc::clone(&access);
            tokio::spawn(async move { access.acquire().await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!free(dir.path(), GATE_FILE));
        waiting.abort();
        let _ = waiting.await;
        for _ in 0..100 {
            if free(dir.path(), GATE_FILE) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(free(dir.path(), GATE_FILE));
    }

    #[tokio::test]
    async fn the_lease_expires_at_its_injected_limit_and_defaults_to_sixty_minutes() {
        assert_eq!(LEASE_LIMIT, Duration::from_secs(3600));
        let dir = pilot_dir();
        let hour = quick(dir.path()).acquire().await.unwrap();
        let left = hour.deadline().unwrap() - std::time::Instant::now();
        assert!(left > Duration::from_secs(3590) && left <= LEASE_LIMIT);
        assert!(!hour.expired());
        drop(hour);
        let short = quick(dir.path())
            .with_limit(Duration::from_millis(30))
            .acquire()
            .await
            .unwrap();
        assert!(!short.expired());
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(short.expired());
    }

    #[tokio::test]
    async fn locks_are_released_on_drop_on_error_paths_and_on_panic() {
        let dir = pilot_dir();
        let access = quick(dir.path());
        let path = dir.path().to_path_buf();
        let crashed = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _lease = runtime.block_on(access.acquire()).unwrap();
            assert!(!free(&path, MODEL_FILE));
            panic!("worker crashed while leased");
        });
        assert!(crashed.join().is_err());
        assert!(free(dir.path(), MODEL_FILE));
        assert!(free(dir.path(), GATE_FILE));

        let broken = tempfile::tempdir().unwrap();
        std::fs::write(broken.path().join(GATE_FILE), "").unwrap();
        std::fs::create_dir(broken.path().join(MODEL_FILE)).unwrap();
        let outcome = quick(broken.path()).acquire().await;
        assert!(matches!(outcome, Err(AccessError::Unavailable(_))));
        assert!(free(broken.path(), GATE_FILE));
    }

    #[tokio::test]
    async fn existing_lock_files_are_never_truncated_replaced_or_created_over() {
        let dir = pilot_dir();
        let before = identity_of(dir.path());
        for access in [quick(dir.path()), quick(dir.path()).creating()] {
            for _ in 0..3 {
                drop(access.acquire().await.unwrap());
            }
        }
        assert_eq!(before, identity_of(dir.path()));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(GATE_FILE)).unwrap(),
            "gate-owner"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(MODEL_FILE)).unwrap(),
            "model-owner"
        );
    }

    #[tokio::test]
    async fn a_volume_without_the_files_is_unavailable_and_nothing_is_created_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = quick(dir.path()).acquire().await;
        assert!(matches!(outcome, Err(AccessError::Unavailable(_))));
        assert!(!dir.path().join(GATE_FILE).exists());
        assert!(!dir.path().join(MODEL_FILE).exists());
        let nested = dir.path().join("a").join("model-lock");
        let lease = quick(&nested).creating().acquire().await.unwrap();
        assert!(nested.join(GATE_FILE).exists());
        assert!(nested.join(MODEL_FILE).exists());
        drop(lease);
        let under_file = dir.path().join("plain");
        std::fs::write(&under_file, "x").unwrap();
        let outcome = quick(&under_file.join("d")).creating().acquire().await;
        assert!(matches!(outcome, Err(AccessError::Unavailable(_))));
    }

    #[tokio::test]
    async fn a_symlinked_lock_file_is_refused() {
        let dir = pilot_dir();
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "x").unwrap();
        std::fs::remove_file(dir.path().join(GATE_FILE)).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(GATE_FILE)).unwrap();
        let outcome = quick(dir.path()).acquire().await;
        assert!(matches!(outcome, Err(AccessError::Unavailable(_))));
    }

    #[test]
    fn lock_attempts_are_classified_as_granted_busy_or_failed() {
        assert_eq!(classify(Ok(())), Ok(()));
        assert_eq!(
            classify(Err(fs4::TryLockError::WouldBlock)),
            Err(AccessError::Busy)
        );
        let failed = fs4::TryLockError::Error(std::io::Error::other("disk"));
        assert!(
            matches!(classify(Err(failed)), Err(AccessError::Unavailable(m)) if m.contains("disk"))
        );
    }

    #[tokio::test]
    async fn the_scripted_access_replays_busy_then_grants() {
        let access = Scripted(std::sync::Mutex::new(vec![Err(AccessError::Busy)]));
        assert!(matches!(access.acquire().await, Err(AccessError::Busy)));
        assert!(access.acquire().await.is_ok());
    }
}
