use crate::effects_audit::{DiffSummary, FileDelta};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Snapshot {
    root: PathBuf,
    tree: String,
}

fn git(root: &Path, index: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_COMMON_DIR",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(var);
    }
    let output = command
        .env("GIT_INDEX_FILE", index)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

struct ScratchIndex(PathBuf);

impl ScratchIndex {
    fn new() -> Option<Self> {
        let dir = std::env::temp_dir().join(format!("nanna-index-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).ok()?;
        Some(Self(dir))
    }

    fn path(&self) -> PathBuf {
        self.0.join("index")
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_tree(root: &Path) -> Option<String> {
    let scratch = ScratchIndex::new()?;
    let index = scratch.path();
    git(root, &index, &["add", "-A", "."])?;
    let tree = git(root, &index, &["write-tree"])?;
    Some(String::from_utf8_lossy(&tree).trim().to_string())
}

impl Snapshot {
    pub fn take(root: &Path) -> Option<Self> {
        Some(Self {
            root: root.to_path_buf(),
            tree: write_tree(root)?,
        })
    }

    fn size(&self, index: &Path, tree: &str, path: &str) -> u64 {
        git(
            &self.root,
            index,
            &["cat-file", "-s", &format!("{tree}:{path}")],
        )
        .and_then(|text| String::from_utf8_lossy(&text).trim().parse().ok())
        .unwrap_or(0)
    }

    pub fn diff_to_worktree(&self) -> Option<DiffSummary> {
        let after = write_tree(&self.root)?;
        let scratch = ScratchIndex::new()?;
        let index = scratch.path();
        let numstat = git(
            &self.root,
            &index,
            &[
                "diff-tree",
                "-r",
                "--numstat",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "-z",
                &self.tree,
                &after,
            ],
        )?;
        let files = String::from_utf8_lossy(&numstat)
            .split('\0')
            .filter_map(|entry| {
                let mut fields = entry.splitn(3, '\t');
                let added = fields.next()?;
                let removed = fields.next()?;
                let path = fields.next()?.to_string();
                Some(FileDelta {
                    added: added.parse().unwrap_or(0),
                    removed: removed.parse().unwrap_or(0),
                    bytes_before: self.size(&index, &self.tree, &path),
                    bytes_after: self.size(&index, &after, &path),
                    path,
                })
            })
            .collect();
        Some(DiffSummary { files })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let index = dir.path().join("unused");
        git(dir.path(), &index, &["init", "-q"]).unwrap();
        std::fs::remove_file(&index).ok();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("dirty.txt"), "already here\n").unwrap();
        dir
    }

    #[test]
    fn only_changes_made_after_the_snapshot_are_reported() {
        let dir = repo();
        let before = Snapshot::take(dir.path()).unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\nthree\n").unwrap();
        std::fs::write(dir.path().join("new.txt"), "hi\n").unwrap();

        let diff = before.diff_to_worktree().unwrap();

        let paths: Vec<&str> = diff.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "new.txt"]);
        assert_eq!(diff.files[0].added, 1);
        assert_eq!(diff.files[0].removed, 1);
        assert_eq!(diff.files[0].bytes_before, 8);
        assert_eq!(diff.files[0].bytes_after, 10);
        assert_eq!(diff.files[1].bytes_before, 0);
    }

    #[test]
    fn taking_snapshots_leaves_the_real_index_alone() {
        let dir = repo();

        Snapshot::take(dir.path()).unwrap();

        assert!(!dir.path().join(".git/index").exists());
    }

    #[test]
    fn a_directory_outside_git_has_no_snapshot() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a"), "x").unwrap();

        assert!(Snapshot::take(dir.path()).is_none());
    }
}
