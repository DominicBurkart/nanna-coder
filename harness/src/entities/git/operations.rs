//! Git operations layer
//!
//! This module provides operations for reading git state from actual repositories
//! using git2-rs.

use super::types::{
    GitBranch, GitCommit, GitDiff, GitFileStatus, GitRepository, GitWorkingDirectory,
};
use git2::{BranchType, Repository, Status, StatusOptions};
use std::path::Path;
use thiserror::Error;

/// Errors that can occur during git operations
#[derive(Error, Debug)]
pub enum GitOperationError {
    #[error("Git error: {0}")]
    Git(#[from] git2::Error),

    #[error("Repository not found at path: {0}")]
    RepositoryNotFound(String),

    #[error("Invalid UTF-8 in git data: {0}")]
    InvalidUtf8(String),

    #[error("No HEAD commit found")]
    NoHeadCommit,

    #[error("Branch not found: {0}")]
    BranchNotFound(String),
}

pub type GitOperationResult<T> = Result<T, GitOperationError>;

/// Read git repository metadata from a path
pub fn read_repository(path: impl AsRef<Path>) -> GitOperationResult<GitRepository> {
    let repo = Repository::open(path.as_ref())?;

    // Get default branch (usually "main" or "master")
    let head = repo.head()?;
    let default_branch = if head.is_branch() {
        head.shorthand()
            .map_err(|_| GitOperationError::InvalidUtf8("branch name".to_string()))?
            .to_string()
    } else {
        "main".to_string() // Fallback
    };

    // Get origin remote URL
    let origin = repo.find_remote("origin").ok();
    let remote_url = origin
        .as_ref()
        .and_then(|r| r.url().ok())
        .unwrap_or("unknown")
        .to_string();

    let mut git_repo = GitRepository::new(remote_url, default_branch);

    // Get all remotes
    let remotes = repo.remotes()?;
    for name in remotes.iter().flatten() {
        if let Ok(remote) = repo.find_remote(name) {
            if let Ok(url) = remote.url() {
                git_repo.add_remote(name.to_string(), url.to_string());
            }
        }
    }

    for submodule in repo.submodules()?.iter() {
        if let Some(path) = submodule.path().to_str() {
            if let Ok(Some(url)) = submodule.url() {
                git_repo.add_submodule(path.to_string(), url.to_string());
            }
        }
    }

    Ok(git_repo)
}

/// Read the current branch
pub fn read_current_branch(path: impl AsRef<Path>) -> GitOperationResult<GitBranch> {
    let repo = Repository::open(path.as_ref())?;
    let head = repo.head()?;

    if !head.is_branch() {
        return Err(GitOperationError::BranchNotFound(
            "detached HEAD".to_string(),
        ));
    }

    let branch_name = head
        .shorthand()
        .map_err(|_| GitOperationError::InvalidUtf8("branch name".to_string()))?
        .to_string();

    let target = head.target().ok_or(GitOperationError::NoHeadCommit)?;
    let sha = target.to_string();

    let mut branch = GitBranch::new_local(branch_name.clone(), sha);

    // Get upstream tracking info
    let git_branch = repo.find_branch(&branch_name, BranchType::Local)?;
    if let Ok(upstream) = git_branch.upstream() {
        if let Ok(upstream_name) = std::str::from_utf8(upstream.name_bytes()?) {
            let upstream_oid = upstream
                .get()
                .target()
                .ok_or(GitOperationError::NoHeadCommit)?;
            let local_oid = head.target().ok_or(GitOperationError::NoHeadCommit)?;

            // Calculate ahead/behind
            let (ahead, behind) = repo.graph_ahead_behind(local_oid, upstream_oid)?;

            branch.set_tracking(upstream_name.to_string(), ahead, behind);
        }
    }

    Ok(branch)
}

/// Read HEAD commit
pub fn read_head_commit(path: impl AsRef<Path>) -> GitOperationResult<GitCommit> {
    let repo = Repository::open(path.as_ref())?;
    let head = repo.head()?;
    let commit_oid = head.target().ok_or(GitOperationError::NoHeadCommit)?;
    read_commit(&repo, commit_oid)
}

/// Read a specific commit
fn read_commit(repo: &Repository, oid: git2::Oid) -> GitOperationResult<GitCommit> {
    let commit_obj = repo.find_commit(oid)?;

    let message = commit_obj.message().unwrap_or("");
    let mut lines = message.lines();
    let title = lines.next().unwrap_or("").to_string();
    let description = lines.collect::<Vec<_>>().join("\n");

    let author = commit_obj.author();
    let author_name = author
        .name()
        .map_err(|_| GitOperationError::InvalidUtf8("author name".to_string()))?
        .to_string();
    let author_email = author
        .email()
        .map_err(|_| GitOperationError::InvalidUtf8("author email".to_string()))?
        .to_string();

    let timestamp_seconds = commit_obj.time().seconds();
    let timestamp = jiff::Timestamp::from_second(timestamp_seconds)
        .map_err(|_| GitOperationError::InvalidUtf8("timestamp".to_string()))?;

    let mut git_commit =
        GitCommit::new(oid.to_string(), title, author_name, author_email, timestamp);
    git_commit.description = description;

    // Add parents
    for parent_id in commit_obj.parent_ids() {
        git_commit.add_parent(parent_id.to_string());
    }

    // Get changed files (this is expensive, so we might want to defer it)
    // For now, we'll leave it empty and populate on demand

    Ok(git_commit)
}

/// Read working directory state
pub fn read_working_directory(path: impl AsRef<Path>) -> GitOperationResult<GitWorkingDirectory> {
    let repo = Repository::open(path.as_ref())?;
    let mut wd = GitWorkingDirectory::new();

    // Get status for each file
    let mut options = StatusOptions::new();
    options
        .include_ignored(true)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .update_index(false);
    let statuses = repo.statuses(Some(&mut options))?;
    for entry in statuses.iter() {
        let path = entry
            .path()
            .map_err(|_| GitOperationError::InvalidUtf8("file path".to_string()))?;

        let status = match entry.status() {
            s if s.contains(Status::INDEX_NEW) => GitFileStatus::Added,
            s if s.contains(Status::INDEX_MODIFIED) => GitFileStatus::Staged,
            s if s.contains(Status::INDEX_DELETED) => GitFileStatus::Deleted,
            s if s.contains(Status::WT_MODIFIED) => GitFileStatus::Modified,
            s if s.contains(Status::WT_NEW) => GitFileStatus::Untracked,
            s if s.contains(Status::WT_DELETED) => GitFileStatus::Deleted,
            s if s.contains(Status::WT_RENAMED) => GitFileStatus::Renamed,
            s if s.contains(Status::IGNORED) => GitFileStatus::Ignored,
            s if s.contains(Status::CONFLICTED) => GitFileStatus::Conflicted,
            _ => GitFileStatus::Unmodified,
        };

        wd.add_file(path.to_string(), status);
    }

    Ok(wd)
}

/// Read all local branches
pub fn read_local_branches(path: impl AsRef<Path>) -> GitOperationResult<Vec<GitBranch>> {
    let repo = Repository::open(path.as_ref())?;
    let mut branches = Vec::new();

    for branch_result in repo.branches(Some(BranchType::Local))? {
        let (branch, _branch_type) = branch_result?;
        if let Ok(name) = std::str::from_utf8(branch.name_bytes()?) {
            let oid = branch
                .get()
                .target()
                .ok_or(GitOperationError::NoHeadCommit)?;
            let sha = oid.to_string();

            let mut git_branch = GitBranch::new_local(name.to_string(), sha);

            // Get upstream info
            if let Ok(upstream) = branch.upstream() {
                if let Ok(upstream_name) = std::str::from_utf8(upstream.name_bytes()?) {
                    let upstream_oid = upstream
                        .get()
                        .target()
                        .ok_or(GitOperationError::NoHeadCommit)?;
                    let (ahead, behind) = repo.graph_ahead_behind(oid, upstream_oid)?;
                    git_branch.set_tracking(upstream_name.to_string(), ahead, behind);
                }
            }

            branches.push(git_branch);
        }
    }

    Ok(branches)
}

/// Read all remote branches
pub fn read_remote_branches(path: impl AsRef<Path>) -> GitOperationResult<Vec<GitBranch>> {
    let repo = Repository::open(path.as_ref())?;
    let mut branches = Vec::new();

    for branch_result in repo.branches(Some(BranchType::Remote))? {
        let (branch, _branch_type) = branch_result?;
        if let Ok(full_name) = std::str::from_utf8(branch.name_bytes()?) {
            // Parse "origin/branch-name" into remote and branch name
            let parts: Vec<&str> = full_name.splitn(2, '/').collect();
            if parts.len() == 2 {
                let remote = parts[0].to_string();
                let name = parts[1].to_string();
                // Skip branches without a valid target (e.g., symbolic refs)
                if let Some(oid) = branch.get().target() {
                    let sha = oid.to_string();
                    branches.push(GitBranch::new_remote(remote, name, sha));
                }
            }
        }
    }

    Ok(branches)
}

/// Calculate diff between two commits
pub fn read_diff(
    path: impl AsRef<Path>,
    from_sha: &str,
    to_sha: &str,
) -> GitOperationResult<GitDiff> {
    let repo = Repository::open(path.as_ref())?;

    let from_oid = git2::Oid::from_str(from_sha)?;
    let to_oid = git2::Oid::from_str(to_sha)?;

    let from_commit = repo.find_commit(from_oid)?;
    let to_commit = repo.find_commit(to_oid)?;

    let from_tree = from_commit.tree()?;
    let to_tree = to_commit.tree()?;

    let diff = repo.diff_tree_to_tree(Some(&from_tree), Some(&to_tree), None)?;

    let mut git_diff = GitDiff::new(from_sha.to_string(), to_sha.to_string());

    let stats = diff.stats()?;
    git_diff.additions = stats.insertions();
    git_diff.deletions = stats.deletions();

    // Get changed files
    diff.foreach(
        &mut |delta, _progress| {
            if let Some(path) = delta.new_file().path() {
                if let Some(path_str) = path.to_str() {
                    git_diff.changed_files.push(path_str.to_string());
                }
            }
            true
        },
        None,
        None,
        None,
    )?;

    Ok(git_diff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::path::PathBuf;

    // Helper to get repository root for tests
    fn get_repo_root() -> PathBuf {
        // Try CARGO_MANIFEST_DIR which points to harness/, go up one level
        if let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") {
            PathBuf::from(manifest_dir).parent().unwrap().to_path_buf()
        } else {
            PathBuf::from("..")
        }
    }

    // Helper to check if we're in a usable git repository (for sandbox compatibility)
    fn has_git_repo() -> bool {
        let repo_path = get_repo_root();
        read_repository(repo_path).is_ok()
    }

    // Tests using current repository - these will exercise actual git2 code paths
    // when running in CI/local development environment

    #[test]
    fn a_commit_time_beyond_the_calendar_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let tree = repo.treebuilder(None).unwrap().write().unwrap();
        let signature = "a <a@example.invalid> 400000000000 +0000";
        let raw = format!("tree {tree}\nauthor {signature}\ncommitter {signature}\n\nfar future\n");
        let oid = repo
            .odb()
            .unwrap()
            .write(git2::ObjectType::Commit, raw.as_bytes())
            .unwrap();

        let error = read_commit(&repo, oid).unwrap_err();

        assert!(error.to_string().contains("timestamp"));
    }

    #[test]
    fn test_read_repository() {
        // Skip in Nix sandbox where .git is not available
        if !has_git_repo() {
            eprintln!("Skipping test_read_repository: no git repository found (Nix sandbox)");
            return;
        }

        // Test reads current repo and verifies structure
        match read_repository(get_repo_root()) {
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("locked") || msg.contains("Permission denied") {
                    eprintln!("Skipping test_read_repository: {}", msg);
                    return;
                }
                panic!("Should read current git repo: {}", e);
            }
            Ok(repo) => {
                assert!(
                    !repo.default_branch.is_empty(),
                    "Should have default branch"
                );
            }
        }
    }

    #[test]
    fn test_read_current_branch() {
        // Skip in Nix sandbox where .git is not available
        if !has_git_repo() {
            eprintln!("Skipping test_read_current_branch: no git repository found (Nix sandbox)");
            return;
        }

        // In CI, the repo may be in detached HEAD state, so this test may fail
        // We handle this gracefully by checking the error type
        match read_current_branch(get_repo_root()) {
            Ok(branch) => {
                assert!(!branch.name.is_empty(), "Branch should have name");
                assert!(!branch.head_sha.is_empty(), "Branch should have SHA");
                assert!(!branch.is_remote, "Current branch should not be remote");
            }
            Err(GitOperationError::BranchNotFound(msg)) if msg.contains("detached HEAD") => {
                // This is expected in CI environments where PRs are checked out in detached HEAD
                // Test passes as the function correctly detected the detached state
            }
            Err(e) => panic!("Unexpected error reading current branch: {}", e),
        }
    }

    #[test]
    fn test_read_head_commit() {
        // Skip in Nix sandbox where .git is not available
        if !has_git_repo() {
            eprintln!("Skipping test_read_head_commit: no git repository found (Nix sandbox)");
            return;
        }

        let commit = read_head_commit(get_repo_root()).expect("Should read HEAD commit");
        assert!(!commit.sha.is_empty(), "Commit should have SHA");
        assert!(!commit.author.is_empty(), "Commit should have author");
        assert!(!commit.title.is_empty(), "Commit should have title");
    }

    #[test]
    fn test_read_working_directory() {
        // Skip in Nix sandbox where .git is not available
        if !has_git_repo() {
            eprintln!(
                "Skipping test_read_working_directory: no git repository found (Nix sandbox)"
            );
            return;
        }

        let _wd = read_working_directory(get_repo_root()).expect("Should read working directory");
        // Working directory state varies, just verify it returns successfully
        // The function returning Ok is sufficient validation
    }

    #[test]
    fn test_read_local_branches() {
        // Skip in Nix sandbox where .git is not available
        if !has_git_repo() {
            eprintln!("Skipping test_read_local_branches: no git repository found (Nix sandbox)");
            return;
        }

        let branches = read_local_branches(get_repo_root()).expect("Should read local branches");
        // In CI environments (especially detached HEAD), we may have 0 or limited branches
        // Just verify the structure is correct for any branches that do exist
        for branch in &branches {
            assert!(!branch.name.is_empty(), "Branch should have name");
            assert!(!branch.head_sha.is_empty(), "Branch should have SHA");
            assert!(!branch.is_remote, "Local branches should not be remote");
        }
    }

    #[test]
    fn test_read_remote_branches() {
        // Skip in Nix sandbox where .git is not available
        if !has_git_repo() {
            eprintln!("Skipping test_read_remote_branches: no git repository found (Nix sandbox)");
            return;
        }

        let branches = read_remote_branches(get_repo_root()).expect("Should read remote branches");
        // Remote branches may or may not exist, but if they do, verify structure
        for branch in &branches {
            assert!(!branch.name.is_empty(), "Branch should have name");
            assert!(!branch.head_sha.is_empty(), "Branch should have SHA");
            assert!(
                branch.is_remote,
                "Remote branches should be marked as remote"
            );
            assert!(
                branch.remote.is_some(),
                "Remote branches should have remote name"
            );
        }
    }

    #[test]
    fn test_invalid_repository_path() {
        let result = read_repository("/nonexistent/invalid/path");
        assert!(result.is_err(), "Should fail for invalid path");
        match result {
            Err(GitOperationError::Git(_)) => {}
            _ => panic!("Expected GitOperationError::Git for invalid path"),
        }
    }

    #[test]
    fn test_invalid_diff_sha() {
        let result = read_diff(get_repo_root(), "invalid_sha_1", "invalid_sha_2");
        assert!(result.is_err(), "Should fail for invalid SHAs");
    }

    fn write_commit(repo: &Repository, author: &[u8]) -> git2::Oid {
        let tree = repo.treebuilder(None).unwrap().write().unwrap();
        let mut raw = format!("tree {tree}\nauthor ").into_bytes();
        raw.extend_from_slice(author);
        raw.extend_from_slice(b" 0 +0000\ncommitter c <c@example.com> 0 +0000\n\nmessage\n");
        repo.odb()
            .unwrap()
            .write(git2::ObjectType::Commit, &raw)
            .unwrap()
    }

    fn repo_with_head(head: &[u8], author: &[u8]) -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let oid = write_commit(&repo, author);
        let mut packed = format!("{oid} ").into_bytes();
        packed.extend_from_slice(head);
        packed.push(b'\n');
        std::fs::write(repo.path().join("packed-refs"), packed).unwrap();
        let mut symbolic = b"ref: ".to_vec();
        symbolic.extend_from_slice(head);
        symbolic.push(b'\n');
        std::fs::write(repo.path().join("HEAD"), symbolic).unwrap();
        (dir, repo)
    }

    fn assert_invalid_utf8<T: std::fmt::Debug>(result: GitOperationResult<T>, what: &str) {
        match result {
            Err(GitOperationError::InvalidUtf8(field)) => assert_eq!(field, what),
            other => panic!("expected invalid UTF-8 {what}, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_branch_name_is_reported() {
        let (dir, _repo) = repo_with_head(b"refs/heads/b\xff", b"a <a@example.com>");

        assert_invalid_utf8(read_repository(dir.path()), "branch name");
        assert_invalid_utf8(read_current_branch(dir.path()), "branch name");
    }

    #[test]
    fn non_utf8_author_name_is_reported() {
        let (dir, _repo) = repo_with_head(b"refs/heads/main", b"a\xff <a@example.com>");

        assert_invalid_utf8(read_head_commit(dir.path()), "author name");
    }

    #[test]
    fn non_utf8_author_email_is_reported() {
        let (dir, _repo) = repo_with_head(b"refs/heads/main", b"a <a\xff@example.com>");

        assert_invalid_utf8(read_head_commit(dir.path()), "author email");
    }

    #[test]
    fn non_utf8_file_path_is_reported() {
        let (dir, repo) = repo_with_head(b"refs/heads/main", b"a <a@example.com>");
        let entry = git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            file_size: 0,
            id: repo.blob(b"").unwrap(),
            flags: 0,
            flags_extended: 0,
            path: b"f\xff".to_vec(),
        };
        let mut index = repo.index().unwrap();
        index.add(&entry).unwrap();
        index.write().unwrap();

        assert_invalid_utf8(read_working_directory(dir.path()), "file path");
    }

    #[test]
    fn submodule_urls_are_read() {
        let (dir, _repo) = repo_with_head(b"refs/heads/main", b"a <a@example.com>");
        std::fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"dep\"]\n\tpath = dep\n\turl = https://example.com/dep.git\n",
        )
        .unwrap();

        let repository = read_repository(dir.path()).unwrap();

        assert_eq!(
            repository.submodules.get("dep").map(String::as_str),
            Some("https://example.com/dep.git")
        );
    }

    #[test]
    fn non_utf8_branch_names_are_skipped_when_listing() {
        let (dir, repo) = repo_with_head(b"refs/heads/main", b"a <a@example.com>");
        let oid = repo.head().unwrap().target().unwrap();
        let mut packed = format!("{oid} refs/heads/main\n{oid} refs/heads/z").into_bytes();
        packed.extend_from_slice(b"\xff\n");
        let remote = format!("{oid} refs/remotes/origin/ok\n{oid} refs/remotes/origin/z");
        packed.extend_from_slice(remote.as_bytes());
        packed.extend_from_slice(b"\xff\n");
        std::fs::write(repo.path().join("packed-refs"), packed).unwrap();

        let local = read_local_branches(dir.path()).unwrap();
        let remote = read_remote_branches(dir.path()).unwrap();

        let local: Vec<&str> = local.iter().map(|b| b.name.as_str()).collect();
        let remote: Vec<&str> = remote.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(local, ["main"]);
        assert_eq!(remote, ["ok"]);
    }

    #[test]
    fn upstream_tracking_and_remotes_are_read() {
        let (dir, repo) = repo_with_head(b"refs/heads/main", b"a <a@example.com>");
        let oid = repo.head().unwrap().target().unwrap();
        let url = "https://example.com/repo.git";
        repo.remote("origin", url).unwrap();
        repo.reference("refs/remotes/origin/main", oid, false, "test")
            .unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("branch.main.remote", "origin").unwrap();
        config
            .set_str("branch.main.merge", "refs/heads/main")
            .unwrap();

        let current = read_current_branch(dir.path()).unwrap();
        let local = read_local_branches(dir.path()).unwrap();
        let repository = read_repository(dir.path()).unwrap();

        assert_eq!(current.upstream.as_deref(), Some("origin/main"));
        assert_eq!((current.ahead, current.behind), (Some(0), Some(0)));
        assert_eq!(local[0].upstream.as_deref(), Some("origin/main"));
        assert_eq!(
            repository.remotes.get("origin").map(String::as_str),
            Some(url)
        );
    }

    fn repo_with_stale_index() -> (tempfile::TempDir, Vec<u8>) {
        let (dir, repo) = repo_with_head(b"refs/heads/main", b"a <a@example.com>");
        let tracked = dir.path().join("tracked");
        std::fs::write(&tracked, "same\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("tracked")).unwrap();
        index.write().unwrap();
        let file = std::fs::File::options().write(true).open(&tracked).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        file.set_modified(old).unwrap();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        (dir, before)
    }

    #[test]
    fn reading_the_working_directory_leaves_the_index_untouched() {
        let (dir, before) = repo_with_stale_index();
        std::fs::write(dir.path().join(".gitignore"), "ignored\n").unwrap();
        std::fs::write(dir.path().join("ignored"), "x").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub").join("new"), "x").unwrap();

        let wd = read_working_directory(dir.path()).unwrap();

        let seen = format!("{wd:?}");
        assert!(seen.contains("ignored"), "{seen}");
        assert!(seen.contains("sub/new"), "{seen}");
        assert_eq!(
            std::fs::read(dir.path().join(".git/index")).unwrap(),
            before
        );
    }

    #[test]
    fn diffing_against_a_revision_leaves_the_index_untouched() {
        let (dir, before) = repo_with_stale_index();

        crate::impact::diff_against(dir.path(), "HEAD").unwrap();

        assert_eq!(
            std::fs::read(dir.path().join(".git/index")).unwrap(),
            before
        );
    }

    #[test]
    fn non_utf8_upstream_name_is_skipped() {
        let (dir, repo) = repo_with_head(b"refs/heads/main", b"a <a@example.com>");
        let oid = repo.head().unwrap().target().unwrap();
        repo.remote("origin", "https://example.com/repo.git")
            .unwrap();
        let mut packed = format!("{oid} refs/heads/main\n{oid} refs/remotes/origin/z").into_bytes();
        packed.extend_from_slice(b"\xff\n");
        std::fs::write(repo.path().join("packed-refs"), packed).unwrap();
        let mut config = std::fs::read(repo.path().join("config")).unwrap();
        config.extend_from_slice(
            b"[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/z\xff\n",
        );
        std::fs::write(repo.path().join("config"), config).unwrap();

        let current = read_current_branch(dir.path()).unwrap();
        let local = read_local_branches(dir.path()).unwrap();

        assert_eq!(current.upstream, None);
        assert_eq!(local[0].upstream, None);
    }

    #[test]
    fn staged_and_modified_files_are_told_apart() {
        let (dir, repo) = repo_with_head(b"refs/heads/main", b"a <a@example.com>");
        std::fs::write(dir.path().join("staged"), "a\n").unwrap();
        std::fs::write(dir.path().join("edited"), "a\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("staged")).unwrap();
        index.add_path(std::path::Path::new("edited")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let who = git2::Signature::now("a", "a@example.com").unwrap();
        repo.commit(Some("HEAD"), &who, &who, "both", &tree, &[&parent])
            .unwrap();
        std::fs::write(dir.path().join("edited"), "changed\n").unwrap();
        std::fs::write(dir.path().join("added"), "new\n").unwrap();
        index.add_path(std::path::Path::new("added")).unwrap();
        index.write().unwrap();

        let wd = read_working_directory(dir.path()).unwrap();

        assert_eq!(wd.files.get("added"), Some(&GitFileStatus::Added));
        assert_eq!(wd.files.get("edited"), Some(&GitFileStatus::Modified));
        assert_eq!(wd.files.get("staged"), None);
        assert_eq!((wd.staged_count, wd.unstaged_count), (1, 1));
    }
}
