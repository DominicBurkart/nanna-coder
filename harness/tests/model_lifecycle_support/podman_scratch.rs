use crate::podman::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const HANG_LIMIT: Duration = Duration::from_secs(120);
pub(crate) const NAP: &str = "297";

pub(crate) fn within<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    within_limit(HANG_LIMIT, work)
}

pub(crate) fn read_pids(path: &Path) -> Vec<i32> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect()
}

pub(crate) fn kill_if_ours(pid: i32, marker: &str) {
    if pid <= 1 || pid == std::process::id() as i32 {
        return;
    }
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
    if cmdline.contains(marker) || cmdline.trim_end().ends_with(&format!(" {NAP}")) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

pub(crate) struct Scratch {
    pub(crate) dir: tempfile::TempDir,
}

impl Scratch {
    pub(crate) fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let marker = self.dir.path().to_str().unwrap_or_default().to_string();
        let entries = fs::read_dir(self.dir.path())
            .into_iter()
            .flatten()
            .flatten();
        for entry in entries {
            if entry.path().extension().is_some_and(|ext| ext == "pid") {
                for pid in read_pids(&entry.path()) {
                    kill_if_ours(pid, &marker);
                }
            }
        }
    }
}
