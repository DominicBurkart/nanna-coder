use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

pub struct Repo {
    dir: TempDir,
    root: PathBuf,
}

impl Repo {
    pub fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let repo = Self { dir, root };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "Fixture"]);
        repo.git(&["config", "user.email", "fixture@example.invalid"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["config", "merge.conflictStyle", "diff3"]);
        repo
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn outside(&self) -> &Path {
        self.dir.path()
    }

    pub fn try_git(&self, args: &[&str]) -> Output {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.root)
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                self.dir.path().join("no-global-config"),
            )
            .env("GIT_EDITOR", "true")
            .env("LC_ALL", "C")
            .args(args)
            .output()
            .unwrap()
    }

    pub fn git(&self, args: &[&str]) -> String {
        let output = self.try_git(args);
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    pub fn write(&self, path: &str, text: &str) {
        let target = self.root.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, text).unwrap();
    }

    pub fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn diverge(
        &self,
        base: &[(&str, &str)],
        ours: &[(&str, Option<&str>)],
        theirs: &[(&str, Option<&str>)],
    ) {
        for (path, text) in base {
            self.write(path, text);
        }
        self.commit("base");
        self.git(&["checkout", "-q", "-b", "other"]);
        self.apply(theirs);
        self.commit("theirs");
        self.git(&["checkout", "-q", "main"]);
        self.apply(ours);
        self.commit("ours");
    }

    fn apply(&self, changes: &[(&str, Option<&str>)]) {
        for (path, text) in changes {
            match text {
                Some(text) => self.write(path, text),
                None => std::fs::remove_file(self.root.join(path)).unwrap(),
            }
        }
    }

    pub fn merge_conflicting(&self) {
        let output = self.try_git(&["merge", "--no-edit", "other"]);
        assert!(!output.status.success(), "the merge did not conflict");
    }
}
