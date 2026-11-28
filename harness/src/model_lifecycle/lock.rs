use super::{LifecycleError, Timer};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FIRST_BACKOFF: Duration = Duration::from_millis(1);
const LAST_BACKOFF: Duration = Duration::from_millis(50);
const REOPEN_LIMIT: u32 = 8;

#[derive(Debug, Clone, Copy)]
pub(super) enum LockMode {
    Shared,
    Exclusive,
}

#[derive(Debug)]
pub(super) struct LockFile {
    file: File,
    path: PathBuf,
}

impl LockFile {
    pub(super) fn identity(&self) -> io::Result<FileIdentity> {
        Ok(FileIdentity {
            path: self.path.clone(),
            node: node(&self.file.metadata()?),
        })
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        if let Err(error) = fs4::FileExt::unlock(&self.file) {
            tracing::warn!(path = %self.path.display(), %error, "unlock failed");
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct FileIdentity {
    path: PathBuf,
    node: (u64, u64),
}

impl FileIdentity {
    pub(super) fn still_named(&self) -> bool {
        std::fs::symlink_metadata(&self.path).is_ok_and(|found| node(&found) == self.node)
    }
}

#[cfg(unix)]
fn node(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn node(metadata: &std::fs::Metadata) -> (u64, u64) {
    (0, metadata.len())
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

pub(super) fn try_lock(path: &Path, mode: LockMode) -> io::Result<Option<LockFile>> {
    match attempt(path, mode)? {
        Attempt::Locked(locked) => Ok(Some(locked)),
        Attempt::Busy | Attempt::Replaced => Ok(None),
    }
}

#[derive(Debug)]
pub(super) enum Attempt {
    Locked(LockFile),
    Busy,
    Replaced,
}

pub(super) fn attempt(path: &Path, mode: LockMode) -> io::Result<Attempt> {
    attempt_while(path, mode, |locked| Ok(locked.identity()?.still_named()))
}

fn attempt_while(
    path: &Path,
    mode: LockMode,
    mut current: impl FnMut(&LockFile) -> io::Result<bool>,
) -> io::Result<Attempt> {
    for _ in 0..REOPEN_LIMIT {
        let file = open(path)?;
        let outcome = match mode {
            LockMode::Shared => fs4::FileExt::try_lock_shared(&file),
            LockMode::Exclusive => fs4::FileExt::try_lock(&file),
        };
        match outcome {
            Ok(()) => {}
            Err(fs4::TryLockError::WouldBlock) => return Ok(Attempt::Busy),
            Err(fs4::TryLockError::Error(error)) => return Err(error),
        }
        let locked = LockFile {
            file,
            path: path.to_path_buf(),
        };
        if current(&locked)? {
            return Ok(Attempt::Locked(locked));
        }
    }
    Ok(Attempt::Replaced)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_lock_file_replaced_on_every_attempt_is_not_reported_as_busy() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("model.watchdog");
        let mut looks = 0;
        let outcome = attempt_while(&path, LockMode::Exclusive, |_| {
            looks += 1;
            Ok(false)
        })
        .expect("attempt");
        assert!(matches!(outcome, Attempt::Replaced), "{outcome:?}");
        assert_eq!(looks, REOPEN_LIMIT);
    }

    #[test]
    fn a_held_lock_is_busy_and_a_free_one_is_taken() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("model.watchdog");
        let first = attempt(&path, LockMode::Exclusive).expect("attempt");
        assert!(matches!(first, Attempt::Locked(_)), "{first:?}");
        let second = attempt(&path, LockMode::Exclusive).expect("attempt");
        assert!(matches!(second, Attempt::Busy), "{second:?}");
    }
}

pub(super) fn is_unheld(lease: &Path) -> io::Result<bool> {
    Ok(try_lock(lease, LockMode::Exclusive)?.is_some())
}

pub(super) fn lock_within(
    path: &Path,
    mode: LockMode,
    timer: &dyn Timer,
    timeout: Duration,
) -> Result<LockFile, LifecycleError> {
    let start = timer.elapsed();
    let mut backoff = FIRST_BACKOFF;
    loop {
        if let Some(locked) = try_lock(path, mode)? {
            return Ok(locked);
        }
        let waited = timer.elapsed().saturating_sub(start);
        if waited >= timeout {
            return Err(LifecycleError::LockTimeout {
                path: path.to_path_buf(),
            });
        }
        timer.pause(backoff.min(timeout - waited));
        backoff = (backoff * 2).min(LAST_BACKOFF);
    }
}
