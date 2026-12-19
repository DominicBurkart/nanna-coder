use std::path::Path;
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn repo(origin: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    if let Some(url) = origin {
        git(dir.path(), &["remote", "add", "origin", url]);
    }
    dir
}

fn nanna(config: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nanna"))
        .args(args)
        .current_dir(cwd)
        .env("NANNA_CONFIG_DIR", config)
        .env_remove("NANNA_MODEL")
        .env_remove("RUST_LOG")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap()
}

fn card(config: &Path, name: &str) -> String {
    std::fs::read_to_string(config.join("agents").join(format!("{name}.toml"))).unwrap()
}

#[test]
fn init_in_a_repository_writes_a_catalog_that_loads_and_names_it() {
    let config = tempfile::tempdir().unwrap();
    let repo = repo(Some("git@github.com:you/demo.git"));
    let out = nanna(config.path(), repo.path(), &["init"]);
    assert!(out.status.success(), "{out:?}");
    for name in ["auditor", "implementer"] {
        assert!(card(config.path(), name).contains("github.com/you/demo"));
    }
    let listed = nanna(
        config.path(),
        repo.path(),
        &["agents", "list", "--repo", "."],
    );
    let table = String::from_utf8_lossy(&listed.stdout);
    assert!(listed.status.success(), "{listed:?}");
    assert!(table.contains("implementer") && table.contains("gemma4:e4b"));
}

#[test]
fn a_second_repository_is_added_and_user_edits_are_kept() {
    let config = tempfile::tempdir().unwrap();
    let first = repo(Some("git@github.com:you/first.git"));
    let second = repo(Some("https://github.com/you/second"));
    assert!(nanna(config.path(), first.path(), &["init"])
        .status
        .success());
    let path = config.path().join("agents/implementer.toml");
    let edited = format!("# mine\n{}", card(config.path(), "implementer"));
    std::fs::write(&path, edited).unwrap();

    assert!(nanna(config.path(), second.path(), &["init"])
        .status
        .success());
    assert!(nanna(config.path(), second.path(), &["init"])
        .status
        .success());

    let text = card(config.path(), "implementer");
    assert!(text.starts_with("# mine\n"));
    assert_eq!(text.matches("github.com/you/first").count(), 1);
    assert_eq!(text.matches("github.com/you/second").count(), 1);
}

#[test]
fn outside_a_repository_init_writes_cards_and_says_what_to_do_next() {
    let config = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let out = nanna(config.path(), elsewhere.path(), &["init"]);
    assert!(out.status.success(), "{out:?}");
    assert!(card(config.path(), "auditor").contains("repos = []"));
    assert!(String::from_utf8_lossy(&out.stdout).contains("nanna init"));
}

#[test]
fn a_named_repository_without_an_origin_is_an_error_that_shows_the_fix() {
    let config = tempfile::tempdir().unwrap();
    let repo = repo(None);
    let out = nanna(config.path(), repo.path(), &["init", "--repo-path", "."]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("git remote add origin"));
}

#[test]
fn the_requested_model_is_written_to_new_cards() {
    let config = tempfile::tempdir().unwrap();
    let repo = repo(Some("git@github.com:you/demo.git"));
    let out = nanna(config.path(), repo.path(), &["init", "--model", "m:1b"]);
    assert!(out.status.success(), "{out:?}");
    assert!(card(config.path(), "implementer").contains("model = \"m:1b\""));
}

#[test]
fn log_lines_never_reach_stdout() {
    let out = Command::new(env!("CARGO_BIN_EXE_nanna"))
        .args(["default-model", "--model", "m:1b"])
        .env("RUST_LOG", "trace")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "m:1b\n");
}

#[test]
fn an_unusable_audit_timeout_stops_the_command_and_names_the_variable() {
    let out = Command::new(env!("CARGO_BIN_EXE_nanna"))
        .args(["default-model", "--model", "m:1b"])
        .env("NANNA_AUDIT_TIMEOUT_SECS", "60s")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("NANNA_AUDIT_TIMEOUT_SECS"));
}
