use std::fs;
use std::path::{Path, PathBuf};

const HUMAN_ONLY: &[&str] = &["HumanAuthority", "apply_human"];

const ALLOWED: &[&str] = &[
    "artifacts/mod.rs",
    "artifacts/audit.rs",
    "artifacts/admin/mod.rs",
    "artifacts/admin/server.rs",
    "artifacts/admin/flow_tests.rs",
    "task/release.rs",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

#[test]
fn only_the_admin_module_and_the_release_path_can_name_the_human_authority() {
    let root = source_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(files.len() > 100);
    let mut users = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let text = fs::read_to_string(&file).unwrap();
        if HUMAN_ONLY.iter().any(|needle| text.contains(needle)) {
            users.push(relative);
        }
    }
    users.sort();
    let mut expected: Vec<&str> = ALLOWED.to_vec();
    expected.sort_unstable();
    assert_eq!(users, expected);
}

#[test]
fn the_constructor_of_the_human_authority_is_private_to_the_admin_module() {
    let text = fs::read_to_string(source_root().join("artifacts/admin/mod.rs")).unwrap();
    assert!(text.contains("pub struct HumanAuthority(());"));
    for file in ["artifacts/admin/server.rs", "artifacts/admin/client.rs"] {
        let text = fs::read_to_string(source_root().join(file)).unwrap();
        assert!(!text.contains("pub fn grant"), "{file}");
    }
    let mut files = Vec::new();
    rust_files(&source_root(), &mut files);
    for file in files {
        let relative = file
            .strip_prefix(source_root())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if relative.starts_with("artifacts/admin/") {
            continue;
        }
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("HumanAuthority(())"), "{relative}");
    }
}

#[test]
fn the_cli_reaches_the_admin_socket_only_and_no_mcp_or_tool_file_serves_it() {
    let root = source_root();
    let main = fs::read_to_string(root.join("main.rs")).unwrap();
    assert!(main.contains("run_command"));
    assert!(!main.contains("apply_human"));
    assert!(!main.contains("HumanAuthority"));
    let mut files = Vec::new();
    rust_files(&root.join("mcp"), &mut files);
    rust_files(&root.join("agent"), &mut files);
    files.push(root.join("tools.rs"));
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let production = text.split("#[cfg(test)]").next().unwrap();
        for needle in [
            "artifacts::admin",
            "admin::serve",
            "apply_human_decision",
            "default_socket_path",
        ] {
            assert!(!production.contains(needle), "{}: {needle}", file.display());
        }
    }
}

#[test]
fn the_daemon_starts_the_admin_listener_on_its_own_socket_not_the_mcp_one() {
    let main = fs::read_to_string(source_root().join("main.rs")).unwrap();
    assert!(main.contains("harness::artifacts::audit::launch"));
    assert!(main.contains("default_socket_path"));
    let audit = fs::read_to_string(source_root().join("artifacts/audit.rs")).unwrap();
    let production = audit.split("#[cfg(test)]").next().unwrap();
    assert!(production.contains("super::admin::serve"));
    assert!(!production.contains("mcp::listen::serve"));
}
