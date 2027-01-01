use fs4::TryLockError;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WAIT_LIMIT: Duration = Duration::from_secs(2);
const RETRY_EVERY: Duration = Duration::from_millis(5);

pub(crate) fn beside(target: &Path, suffix: &str) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[derive(Debug)]
pub(crate) struct FileLock(File);

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.0);
    }
}

#[cfg(test)]
impl FileLock {
    pub(crate) fn handle_for_a_child(&self) -> File {
        self.0.try_clone().unwrap()
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

pub(crate) fn try_exclusive(path: &Path) -> io::Result<Option<FileLock>> {
    let file = open_lock_file(path)?;
    outcome(fs4::FileExt::try_lock(&file)).map(|held| held.then(|| FileLock(file)))
}

fn outcome(attempt: Result<(), TryLockError>) -> io::Result<bool> {
    match attempt {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

pub(crate) fn exclusive(target: &Path) -> io::Result<FileLock> {
    let path = beside(target, ".lock");
    let started = Instant::now();
    let mut held = try_exclusive(&path)?;
    while held.is_none() && started.elapsed() < WAIT_LIMIT {
        std::thread::sleep(RETRY_EVERY);
        held = try_exclusive(&path)?;
    }
    held.ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_lock_times_out_and_is_free_again_once_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("sub").join("f.json");
        let first = exclusive(&target).unwrap();
        let refused = exclusive(&target).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
        drop(first);
        assert!(exclusive(&target).is_ok());
    }

    #[test]
    fn a_waiter_gets_the_lock_when_the_holder_releases_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("f.json");
        let first = exclusive(&target).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(first);
        });
        assert!(exclusive(&target).is_ok());
        release.join().unwrap();
    }

    #[test]
    fn a_failed_lock_call_is_an_error_not_a_holder() {
        let failed = TryLockError::Error(io::Error::other("flock failed"));
        assert!(outcome(Err(failed)).is_err());
    }
}
