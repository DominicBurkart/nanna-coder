use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/check-mcp-binary.sh")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn commit(repo: &Path, file: &str, body: &str) -> String {
    let path = repo.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "c"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn fake_binary(dir: &Path, version_line: &str) -> PathBuf {
    let bin = dir.join("nanna");
    std::fs::write(&bin, format!("#!/bin/sh\necho '{version_line}'\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn claude_json(dir: &Path, command: &str) -> PathBuf {
    let path = dir.join("claude.json");
    std::fs::write(
        &path,
        format!(
            r#"{{"mcpServers":{{"nanna":{{"type":"stdio","command":"{command}","args":["mcp-serve"]}}}}}}"#
        ),
    )
    .unwrap();
    path
}

fn run(repo: &Path, json: &Path) -> Output {
    Command::new("bash")
        .arg(script())
        .arg("--claude-json")
        .arg(json)
        .arg("--repo")
        .arg(repo)
        .output()
        .unwrap()
}

fn setup() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    (tmp, repo)
}

#[test]
fn a_binary_built_at_head_is_fresh() {
    let (tmp, repo) = setup();
    let head = commit(&repo, "harness/src/main.rs", "a");
    let bin = fake_binary(tmp.path(), &format!("nanna 0.1.0 ({head})"));
    let json = claude_json(tmp.path(), bin.to_str().unwrap());
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn a_binary_behind_head_with_relevant_changes_is_stale() {
    let (tmp, repo) = setup();
    let old = commit(&repo, "harness/src/main.rs", "a");
    commit(&repo, "harness/src/main.rs", "b");
    let bin = fake_binary(tmp.path(), &format!("nanna 0.1.0 ({old})"));
    let json = claude_json(tmp.path(), bin.to_str().unwrap());
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("stale"));
}

#[test]
fn a_binary_behind_head_with_only_unrelated_changes_is_fresh() {
    let (tmp, repo) = setup();
    let old = commit(&repo, "harness/src/main.rs", "a");
    commit(&repo, "docs/notes.md", "b");
    let bin = fake_binary(tmp.path(), &format!("nanna 0.1.0 ({old})"));
    let json = claude_json(tmp.path(), bin.to_str().unwrap());
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn a_missing_binary_is_an_error() {
    let (tmp, repo) = setup();
    commit(&repo, "harness/src/main.rs", "a");
    let json = claude_json(tmp.path(), "/nonexistent/nanna");
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not executable"));
}

#[test]
fn a_binary_without_an_embedded_rev_is_an_error() {
    let (tmp, repo) = setup();
    commit(&repo, "harness/src/main.rs", "a");
    let bin = fake_binary(tmp.path(), "nanna 0.1.0 (unknown)");
    let json = claude_json(tmp.path(), bin.to_str().unwrap());
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn an_unregistered_server_is_an_error() {
    let (tmp, repo) = setup();
    commit(&repo, "harness/src/main.rs", "a");
    let json = tmp.path().join("claude.json");
    std::fs::write(&json, r#"{"mcpServers":{}}"#).unwrap();
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn a_change_only_in_a_path_dependency_makes_the_binary_stale() {
    let (tmp, repo) = setup();
    let old = commit(&repo, "harness/src/main.rs", "a");
    commit(&repo, "image-builder/src/lib.rs", "b");
    let bin = fake_binary(tmp.path(), &format!("nanna 0.1.0 ({old})"));
    let json = claude_json(tmp.path(), bin.to_str().unwrap());
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn a_binary_built_from_a_dirty_tree_at_head_is_stale() {
    let (tmp, repo) = setup();
    let head = commit(&repo, "harness/src/main.rs", "a");
    let bin = fake_binary(tmp.path(), &format!("nanna 0.1.0 ({head}-dirty)"));
    let json = claude_json(tmp.path(), bin.to_str().unwrap());
    let out = run(&repo, &json);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("dirty"));
}
