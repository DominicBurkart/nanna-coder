#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("harness lives inside the workspace")
        .to_path_buf()
}

fn script(name: &str) -> Option<PathBuf> {
    let path = repo_root().join("scripts/conflicts").join(name);
    if path.is_file() {
        return Some(path);
    }
    assert!(
        std::env::var_os("NIX_BUILD_TOP").is_some(),
        "{} is missing outside a nix build sandbox",
        path.display()
    );
    None
}

fn python(args: &[&std::ffi::OsStr]) -> Output {
    let mut command = Command::new("python3");
    command.arg("-I").args(args);
    command.env_remove("NANNA_MODEL_LOCK_TURN");
    command.env_remove("NANNA_CONFLICTS_DIR");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .output()
        .expect("python3 is required for the conflict corpus checks")
}

fn report(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn corpus_builder_script_tests_pass() {
    let Some(tests) = script("test_build_corpus.py") else {
        return;
    };
    let output = python(&[tests.as_os_str()]);
    assert!(output.status.success(), "{}", report(&output));
}

#[test]
fn eval_runner_script_tests_pass() {
    let Some(tests) = script("test_eval_conflicts.py") else {
        return;
    };
    let output = python(&[tests.as_os_str()]);
    assert!(output.status.success(), "{}", report(&output));
}

#[test]
fn stage_b_report_script_tests_pass() {
    let Some(tests) = script("test_report_stage_b.py") else {
        return;
    };
    let output = python(&[tests.as_os_str()]);
    assert!(output.status.success(), "{}", report(&output));
}

#[test]
fn committed_conflict_artifacts_do_not_leak() {
    let Some(builder) = script("build_corpus.py") else {
        return;
    };
    let root = repo_root();
    let output = python(&[
        builder.as_os_str(),
        "leak-scan".as_ref(),
        "--repo-root".as_ref(),
        root.as_os_str(),
    ]);
    assert!(output.status.success(), "{}", report(&output));
}

#[test]
fn leak_scan_fails_on_a_planted_leak() {
    let Some(builder) = script("build_corpus.py") else {
        return;
    };
    let planted = tempfile::tempdir().expect("temporary directory");
    let local = planted.path().join("local");
    let root = planted.path().join("root");
    std::fs::create_dir_all(&local).expect("local directory");
    std::fs::create_dir_all(root.join("evals/scorecards")).expect("scorecards directory");
    std::fs::write(local.join("denylist.txt"), "planted-secret-project\n").expect("denylist");
    std::fs::write(
        root.join("evals/scorecards/index.jsonl"),
        "{\"note\": \"planted-secret-project\"}\n",
    )
    .expect("planted row");
    let output = python(&[
        builder.as_os_str(),
        "--local-dir".as_ref(),
        local.as_os_str(),
        "leak-scan".as_ref(),
        "--repo-root".as_ref(),
        root.as_os_str(),
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", report(&output));
    assert!(!report(&output).contains("planted-secret-project"));
}
