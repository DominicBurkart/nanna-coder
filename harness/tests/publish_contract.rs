use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const PUBLISHED: [&str; 4] = [
    "nanna",
    "nanna-effects",
    "nanna-image-builder",
    "nanna-model",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("harness lives inside the workspace")
        .to_path_buf()
}

fn metadata() -> Value {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--offline",
        ])
        .arg("--manifest-path")
        .arg(workspace_root().join("Cargo.toml"))
        .output()
        .expect("cargo metadata runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    serde_json::from_slice(&output.stdout).expect("cargo metadata emits json")
}

fn packages(meta: &Value) -> Vec<&Value> {
    meta["packages"]
        .as_array()
        .expect("packages array")
        .iter()
        .collect()
}

fn named<'a>(meta: &'a Value, name: &str) -> &'a Value {
    packages(meta)
        .into_iter()
        .find(|p| p["name"] == name)
        .expect("package is in the workspace")
}

fn workspace_version(meta: &Value) -> String {
    named(meta, "nanna")["version"]
        .as_str()
        .expect("version string")
        .to_string()
}

fn requirement_pins(req: &str, version: &str) -> bool {
    let trimmed = req.trim_start_matches(['=', '^']);
    trimmed == version
}

#[test]
fn workspace_publishes_exactly_the_four_release_crates() {
    let meta = metadata();
    let published: BTreeSet<String> = packages(&meta)
        .iter()
        .filter(|p| p["publish"].is_null())
        .map(|p| p["name"].as_str().expect("name").to_string())
        .collect();
    let expected: BTreeSet<String> = PUBLISHED.iter().map(|s| s.to_string()).collect();
    assert_eq!(published, expected);
}

#[test]
fn every_other_workspace_package_is_marked_unpublishable() {
    let meta = metadata();
    for package in packages(&meta) {
        let name = package["name"].as_str().expect("name");
        if PUBLISHED.contains(&name) {
            continue;
        }
        assert_eq!(package["publish"], serde_json::json!([]), "{name}");
    }
}

#[test]
fn every_release_crate_is_publishable() {
    let meta = metadata();
    for name in PUBLISHED {
        let package = named(&meta, name);
        assert!(
            package["publish"].is_null(),
            "{name} must not restrict publishing, got {}",
            package["publish"]
        );
    }
}

#[test]
fn every_release_crate_shares_one_version() {
    let meta = metadata();
    let version = workspace_version(&meta);
    for name in PUBLISHED {
        assert_eq!(named(&meta, name)["version"], version.as_str(), "{name}");
    }
}

#[test]
fn internal_dependencies_carry_a_version_that_matches_the_release() {
    let meta = metadata();
    let version = workspace_version(&meta);
    let mut edges = BTreeSet::new();
    for package in packages(&meta) {
        for dep in package["dependencies"].as_array().expect("dependencies") {
            let internal = dep["path"].is_string();
            let published_kind = dep["kind"].is_null() || dep["kind"] == "build";
            if !(internal && published_kind) {
                continue;
            }
            let req = dep["req"].as_str().expect("req");
            assert_ne!(
                req, "*",
                "{} depends on {} by path only; crates.io rejects that",
                package["name"], dep["name"]
            );
            assert!(
                requirement_pins(req, &version),
                "{} requires {} {req} but the release version is {version}",
                package["name"],
                dep["name"]
            );
            edges.insert((
                package["name"].as_str().expect("name").to_string(),
                dep["name"].as_str().expect("dep name").to_string(),
            ));
        }
    }
    let expected: BTreeSet<(String, String)> = [
        ("nanna", "nanna-effects"),
        ("nanna", "nanna-image-builder"),
        ("nanna", "nanna-model"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(edges, expected);
}

#[test]
fn every_release_crate_declares_registry_metadata() {
    let meta = metadata();
    for name in PUBLISHED {
        let package = named(&meta, name);
        for field in ["license", "description", "repository"] {
            let value = package[field].as_str().unwrap_or("");
            assert!(!value.trim().is_empty(), "{name} is missing {field}");
        }
        assert_eq!(package["license"], "MIT OR Apache-2.0", "{name}");
    }
}

#[test]
fn every_release_crate_ships_both_license_texts() {
    let meta = metadata();
    for name in PUBLISHED {
        let manifest = PathBuf::from(named(&meta, name)["manifest_path"].as_str().expect("path"));
        let dir = manifest.parent().expect("crate dir");
        for file in ["LICENSE-MIT", "LICENSE-APACHE"] {
            let path = dir.join(file);
            assert!(path.is_file(), "{name} does not ship {file}");
            let root = std::fs::read(workspace_root().join(file)).expect("root license");
            assert_eq!(
                std::fs::read(&path).expect("crate license"),
                root,
                "{name}'s {file} differs from the workspace copy"
            );
        }
    }
}

#[test]
fn nanna_package_provides_the_nanna_executable() {
    let meta = metadata();
    let package = named(&meta, "nanna");
    let has_bin = package["targets"]
        .as_array()
        .expect("targets")
        .iter()
        .any(|t| {
            t["name"] == "nanna"
                && t["kind"]
                    .as_array()
                    .is_some_and(|k| k.iter().any(|k| k == "bin"))
        });
    assert!(has_bin, "the nanna package must build the nanna binary");
}

#[test]
fn nanna_package_exposes_the_nanna_library() {
    let meta = metadata();
    let package = named(&meta, "nanna");
    let libs: Vec<&str> = package["targets"]
        .as_array()
        .expect("targets")
        .iter()
        .filter(|t| {
            t["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|k| k == "lib"))
        })
        .map(|t| t["name"].as_str().expect("target name"))
        .collect();
    assert_eq!(libs, ["nanna"]);
}

#[test]
fn eval_binaries_stay_behind_the_eval_runner_feature() {
    let meta = metadata();
    let package = named(&meta, "nanna");
    for target in package["targets"].as_array().expect("targets") {
        let is_bin = target["kind"]
            .as_array()
            .is_some_and(|k| k.iter().any(|k| k == "bin"));
        if !is_bin || target["name"] == "nanna" {
            continue;
        }
        let features = target["required-features"]
            .as_array()
            .expect("required-features");
        assert!(
            features.iter().any(|f| f == "eval-runner"),
            "binary {} must require eval-runner so a crates.io install does not ship it",
            target["name"]
        );
    }
}

const FULLSTACK_FIXTURE_PACKAGE: &str = "api";

fn instruction_files() -> Vec<PathBuf> {
    let root = workspace_root();
    let mut files: Vec<PathBuf> = [
        "README.md",
        "TESTING.md",
        "CONTRIBUTING.md",
        "AGENTS.md",
        "harness/src/action_auditor/message_eval.rs",
    ]
    .iter()
    .map(|name| root.join(name))
    .filter(|path| path.is_file())
    .collect();
    for (dir, extension) in [
        (".github/workflows", "yml"),
        ("docs", "md"),
        ("scripts", "sh"),
        ("nix", "nix"),
        ("harness/examples", "rs"),
        ("harness/tests", "rs"),
    ] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
            continue;
        };
        files.extend(entries.map(|e| e.expect("entry").path()).filter(|path| {
            path.extension().is_some_and(|e| e == extension)
                && !path.ends_with("tests/publish_contract.rs")
                && !path.ends_with("tests/tool_coverage_tests.rs")
        }));
    }
    files
}

fn cargo_selections(text: &str) -> Vec<(&str, &str)> {
    let mut selections = Vec::new();
    for line in text.lines() {
        let mut words = line
            .split(|c: char| c.is_whitespace() || "\"'`,[]()&;|".contains(c))
            .filter(|w| !w.is_empty())
            .skip_while(|w| *w != "cargo");
        while let Some(word) = words.next() {
            if word == "--" {
                break;
            }
            let (flag, inline) = match word.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (word, None),
            };
            if !matches!(flag, "-p" | "--package" | "--bin") {
                continue;
            }
            let Some(value) = inline.or_else(|| words.next()) else {
                continue;
            };
            if value
                .chars()
                .all(|c| c.is_alphanumeric() || "-_".contains(c))
            {
                selections.push((flag, value));
            }
        }
    }
    selections
}

#[test]
fn cargo_selections_reads_every_spelling() {
    let text = "run `cargo test -p a --bin=b -- --package c`.\n\
                [\"cargo\", \"run\", \"--bin\", \"d\", \"--\", \"--help\"]\n\
                mkdir -p e\n\
                cargo build --package $NAME";
    assert_eq!(
        cargo_selections(text),
        [("-p", "a"), ("--bin", "b"), ("--bin", "d")]
    );
}

#[test]
fn documented_cargo_commands_name_existing_packages_and_binaries() {
    let meta = metadata();
    let names: BTreeSet<&str> = packages(&meta)
        .iter()
        .map(|p| p["name"].as_str().expect("name"))
        .chain([FULLSTACK_FIXTURE_PACKAGE])
        .collect();
    let bins: BTreeSet<&str> = packages(&meta)
        .iter()
        .flat_map(|p| p["targets"].as_array().expect("targets"))
        .filter(|t| {
            t["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|k| k == "bin"))
        })
        .map(|t| t["name"].as_str().expect("target name"))
        .collect();
    let mut stale = Vec::new();
    for path in instruction_files() {
        let text = std::fs::read_to_string(&path).expect("instruction file");
        for (flag, value) in cargo_selections(&text) {
            let known = if flag == "--bin" { &bins } else { &names };
            if !known.contains(value) {
                stale.push(format!("{}: {flag} {value}", path.display()));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "stale cargo commands:\n{}",
        stale.join("\n")
    );
}
