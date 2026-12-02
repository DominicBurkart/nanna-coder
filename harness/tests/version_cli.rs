use std::process::Command;

#[test]
fn version_reports_the_revision_the_binary_was_built_from() {
    let out = Command::new(env!("CARGO_BIN_EXE_nanna"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let expected = format!("({})", env!("NANNA_GIT_REV"));
    assert!(text.trim().ends_with(&expected), "{text:?} vs {expected}");
    let rev = env!("NANNA_GIT_REV");
    let base = rev.strip_suffix("-dirty").unwrap_or(rev);
    assert!(
        base == "unknown" || (base.len() == 40 && base.chars().all(|c| c.is_ascii_hexdigit())),
        "{rev}"
    );

    if base != "unknown" {
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .env_remove("GIT_INDEX_FILE")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        if head.status.success() {
            assert_eq!(base, String::from_utf8_lossy(&head.stdout).trim());
        }
    }
}
