use async_trait::async_trait;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccessError {
    #[error("the model is held by another user")]
    Busy,
    #[error("model access failed: {0}")]
    Unavailable(String),
}

pub trait ModelLease: Send {}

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

#[derive(Debug, Clone)]
pub struct LockFileAccess {
    path: PathBuf,
}

struct Held(#[allow(dead_code)] std::fs::File);

impl ModelLease for Held {}

impl LockFileAccess {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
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

#[async_trait]
impl ModelAccess for LockFileAccess {
    async fn acquire(&self) -> Result<Box<dyn ModelLease>, AccessError> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(unavailable)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY)
                .open(&path)
                .map_err(unavailable)?;
            classify(fs4::FileExt::try_lock(&file))?;
            Ok(Box::new(Held(file)) as Box<dyn ModelLease>)
        })
        .await
        .map_err(unavailable)?
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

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

    #[tokio::test]
    async fn the_noop_access_always_grants() {
        let access = NoopAccess;
        assert!(access.acquire().await.is_ok());
        assert!(access.acquire().await.is_ok());
    }

    #[tokio::test]
    async fn the_lock_file_grants_one_holder_at_a_time_and_frees_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("model.lock");
        let access = LockFileAccess::new(&path);
        assert_eq!(access.path(), path);
        let first = access.acquire().await.unwrap();
        assert!(matches!(access.acquire().await, Err(AccessError::Busy)));
        let other = LockFileAccess::new(&path);
        assert!(matches!(other.acquire().await, Err(AccessError::Busy)));
        drop(first);
        let again = access.acquire().await.unwrap();
        drop(again);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn an_unusable_lock_path_is_unavailable_not_busy() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let under_file = LockFileAccess::new(blocker.join("model.lock"));
        assert!(matches!(
            under_file.acquire().await,
            Err(AccessError::Unavailable(_))
        ));
        let target = dir.path().join("target");
        std::fs::write(&target, "x").unwrap();
        let link = dir.path().join("link.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(
            LockFileAccess::new(&link).acquire().await,
            Err(AccessError::Unavailable(_))
        ));
        let directory = LockFileAccess::new(dir.path());
        assert!(matches!(
            directory.acquire().await,
            Err(AccessError::Unavailable(_))
        ));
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
