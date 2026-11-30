use harness::effects::EffectClass;
use harness::identity::AgentIdentity;
use harness::scope::{DenialReason, PathAccess};
use harness::tools::{create_tool_registry, create_tool_registry_for, ToolError, ToolRegistry};
use proptest::prelude::*;
use serde_json::{json, Value};
use std::path::Path;

fn identity(tools: &[&str], paths: &[&str]) -> AgentIdentity {
    let quote = |items: &[&str]| {
        items
            .iter()
            .map(|i| format!("\"{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let toml = format!(
        r#"
[identity]
name = "editor"
description = "Edits code."
loop = "inner"
model = "gemma4:e4b"
system_prompt = {{ inline = "Edit." }}

[scope]
repos = []
paths = [{paths}]
max_effect = "workspace"
tools = [{tools}]

[limits]
max_iterations = 10
max_wall_clock_secs = 60
max_concurrent = 1
"#,
        paths = quote(paths),
        tools = quote(tools),
    );
    AgentIdentity::from_toml_str(&toml, "editor.toml").unwrap()
}

fn registry(root: &Path, tools: &[&str], paths: &[&str]) -> ToolRegistry {
    create_tool_registry_for(root, &identity(tools, paths)).unwrap()
}

fn names(registry: &ToolRegistry) -> Vec<String> {
    let mut names: Vec<String> = registry
        .list_tools()
        .iter()
        .map(|s| s.to_string())
        .collect();
    names.sort();
    names
}

fn workspace_with(name: &str, content: &[u8]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join(name);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(target, content).unwrap();
    dir
}

async fn insert(root: &Path, args: Value) -> Result<Value, ToolError> {
    create_tool_registry(root)
        .execute("insert_line", args)
        .await
}

async fn inserted(before: &str, line: u64, content: &str) -> String {
    let dir = workspace_with("a.rs", before.as_bytes());
    let args = json!({"path": "a.rs", "line": line, "content": content});
    insert(dir.path(), args).await.unwrap();
    std::fs::read_to_string(dir.path().join("a.rs")).unwrap()
}

async fn refused(before: &[u8], args: Value) -> String {
    let dir = workspace_with("a.rs", before);
    let err = insert(dir.path(), args.clone()).await.unwrap_err();
    assert!(
        matches!(err, ToolError::InvalidArguments { .. }),
        "{args}: {err:?}"
    );
    assert_eq!(
        std::fs::read(dir.path().join("a.rs")).unwrap(),
        before,
        "{args}"
    );
    err.to_string()
}

#[tokio::test]
async fn content_goes_before_the_named_line_and_no_line_changes() {
    for (line, expected) in [
        (1, "new\none\ntwo\nthree\n"),
        (2, "one\nnew\ntwo\nthree\n"),
        (3, "one\ntwo\nnew\nthree\n"),
        (4, "one\ntwo\nthree\nnew\n"),
    ] {
        assert_eq!(
            inserted("one\ntwo\nthree\n", line, "new").await,
            expected,
            "line {line}"
        );
    }
}

#[tokio::test]
async fn a_trailing_newline_is_added_only_when_it_is_missing() {
    assert_eq!(inserted("one\n", 1, "new\n").await, "new\none\n");
    assert_eq!(inserted("one\n", 1, "a\nb").await, "a\nb\none\n");
    assert_eq!(inserted("one\n", 1, "a\n\n").await, "a\n\none\n");
    assert_eq!(inserted("one\n", 1, "\n").await, "\none\n");
}

#[tokio::test]
async fn appending_to_a_file_without_a_final_newline_ends_the_last_line_first() {
    assert_eq!(inserted("one\ntwo", 3, "new").await, "one\ntwo\nnew\n");
    assert_eq!(inserted("one\ntwo", 2, "new").await, "one\nnew\ntwo");
    assert_eq!(
        inserted("one\r\ntwo", 3, "new").await,
        "one\r\ntwo\r\nnew\r\n"
    );
}

#[tokio::test]
async fn line_one_is_valid_on_an_empty_file() {
    assert_eq!(inserted("", 1, "new").await, "new\n");
}

#[tokio::test]
async fn a_crlf_file_keeps_crlf() {
    for content in ["a\nb", "a\r\nb\r\n"] {
        assert_eq!(
            inserted("one\r\ntwo\r\n", 2, content).await,
            "one\r\na\r\nb\r\ntwo\r\n",
            "{content:?}"
        );
    }
}

#[tokio::test]
async fn a_byte_order_mark_stays_at_the_start_of_the_file() {
    assert_eq!(
        inserted("\u{feff}one\ntwo\n", 1, "new").await,
        "\u{feff}new\none\ntwo\n"
    );
    assert_eq!(
        inserted("\u{feff}one\n", 2, "new").await,
        "\u{feff}one\nnew\n"
    );
}

#[tokio::test]
async fn the_result_names_the_place_and_shows_the_surrounding_lines() {
    let dir = workspace_with("a.rs", b"1\n2\n3\n4\n5\n6\n");
    let args = json!({"path": "a.rs", "line": 4, "content": "x\ny"});
    let result = insert(dir.path(), args).await.unwrap();
    assert_eq!(result["path"], "a.rs");
    assert_eq!(result["line"], 4);
    assert_eq!(result["lines_inserted"], 2);
    assert_eq!(result["total_lines"], 8);
    assert_eq!(result["success"], true);
    assert_eq!(
        result["snippet"],
        "     2  2\n     3  3\n     4  x\n     5  y\n     6  4\n     7  5"
    );
}

#[tokio::test]
async fn a_line_outside_the_file_names_the_valid_range() {
    for line in [0, 5, 400] {
        let args = json!({"path": "a.rs", "line": line, "content": "x"});
        let message = refused(b"1\n2\n3\n", args).await;
        for needle in ["from 1 to 4", "a.rs has 3 lines", "Nothing was written"] {
            assert!(message.contains(needle), "{line} {needle}: {message}");
        }
    }
    let args = json!({"path": "a.rs", "line": 2, "content": "x"});
    let message = refused(b"", args).await;
    assert!(message.contains("from 1 to 1"), "{message}");
}

#[tokio::test]
async fn arguments_are_strict() {
    for (args, needle) in [
        (json!({"line": 1, "content": "x"}), "'path'"),
        (json!({"path": "a.rs", "content": "x"}), "'line'"),
        (json!({"path": "a.rs", "line": 1}), "'content'"),
        (json!({"path": 3, "line": 1, "content": "x"}), "'path'"),
        (
            json!({"path": "a.rs", "line": "1", "content": "x"}),
            "'line'",
        ),
        (
            json!({"path": "a.rs", "line": 1.0, "content": "x"}),
            "'line'",
        ),
        (
            json!({"path": "a.rs", "line": -1, "content": "x"}),
            "'line'",
        ),
        (
            json!({"path": "a.rs", "line": null, "content": "x"}),
            "'line'",
        ),
        (
            json!({"path": "a.rs", "line": 1, "content": ["x"]}),
            "'content'",
        ),
        (json!({"path": "a.rs", "line": 1, "content": ""}), "empty"),
        (
            json!({"path": "a.rs", "line": 1, "content": "x", "new_string": "y"}),
            "'new_string'",
        ),
        (json!(["a.rs", 1, "x"]), "object"),
    ] {
        let message = refused(b"1\n", args.clone()).await;
        assert!(message.contains(needle), "{args}: {message}");
    }
}

#[tokio::test]
async fn missing_files_directories_binaries_and_oversize_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let args = |path: &str| json!({"path": path, "line": 1, "content": "x"});
    let message = |err: ToolError| err.to_string();
    let missing = message(insert(dir.path(), args("new.rs")).await.unwrap_err());
    for needle in ["new.rs does not exist", "insert_line", "write_file"] {
        assert!(missing.contains(needle), "{needle}: {missing}");
    }
    assert!(!dir.path().join("new.rs").exists());
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let sub = message(insert(dir.path(), args("sub")).await.unwrap_err());
    assert!(sub.contains("not a file"), "{sub}");
    for bytes in [vec![0xff, 0xfe], b"a\0b".to_vec()] {
        let binary = refused(&bytes, args("a.rs")).await;
        assert!(
            binary.contains("binary") && binary.contains("insert_line"),
            "{binary}"
        );
    }
    let big = vec![b'a'; 9 * 1024 * 1024];
    let large = refused(&big, args("a.rs")).await;
    assert!(large.contains("too large for insert_line"), "{large}");
    let grown = json!({"path": "a.rs", "line": 1, "content": "b".repeat(9 * 1024 * 1024)});
    let grown = refused(b"a\n", grown).await;
    assert!(grown.contains("too large for insert_line"), "{grown}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_through_a_file_is_an_error_and_writes_nothing() {
    let dir = workspace_with("a.rs", b"1\n");
    let args = json!({"path": "a.rs/b.rs", "line": 1, "content": "x"});
    insert(dir.path(), args).await.unwrap_err();
    assert_eq!(std::fs::read(dir.path().join("a.rs")).unwrap(), b"1\n");
}

#[tokio::test]
async fn paths_outside_scope_paths_are_denied_like_write_file() {
    let dir = workspace_with("api/a.rs", b"old\n");
    std::fs::write(dir.path().join("Cargo.toml"), "old\n").unwrap();
    let registry = registry(dir.path(), &["insert_line"], &["api/**"]);
    let args = |path: &str| json!({"path": path, "line": 1, "content": "new"});
    registry
        .execute("insert_line", args("api/a.rs"))
        .await
        .unwrap();
    let err = registry
        .execute("insert_line", args("Cargo.toml"))
        .await
        .unwrap_err();
    match err {
        ToolError::ScopeDenied(denial) => {
            assert_eq!(denial.tool, "insert_line");
            assert_eq!(
                denial.reason,
                DenialReason::PathOutsideScope {
                    access: PathAccess::Write,
                    path: "Cargo.toml".to_string()
                }
            );
        }
        other => panic!("expected ScopeDenied, got {other:?}"),
    }
    assert_eq!(registry.denial_count(), 1);
    assert_eq!(
        std::fs::read(dir.path().join("Cargo.toml")).unwrap(),
        b"old\n"
    );
}

#[tokio::test]
async fn protected_paths_and_escapes_are_refused() {
    let outer = tempfile::tempdir().unwrap();
    let inner = outer.path().join("ws");
    std::fs::create_dir_all(inner.join(".nanna/agents")).unwrap();
    std::fs::write(inner.join(".nanna/agents/x.toml"), "old\n").unwrap();
    std::fs::write(outer.path().join("secret.txt"), "old\n").unwrap();
    let args = |path: &str| json!({"path": path, "line": 1, "content": "new"});
    let err = insert(&inner, args(".nanna/agents/x.toml"))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::ProtectedPath(_)), "{err:?}");
    let err = insert(&inner, args("../secret.txt")).await.unwrap_err();
    assert!(
        matches!(err, ToolError::PathSecurityViolation { .. }),
        "{err:?}"
    );
    for file in [
        inner.join(".nanna/agents/x.toml"),
        outer.path().join("secret.txt"),
    ] {
        assert_eq!(std::fs::read(file).unwrap(), b"old\n");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_hardlinked_file_is_refused_and_both_names_keep_their_content() {
    let dir = workspace_with("a.txt", b"shared\n");
    std::fs::hard_link(dir.path().join("a.txt"), dir.path().join("b.txt")).unwrap();
    let args = json!({"path": "b.txt", "line": 1, "content": "changed"});
    let err = insert(dir.path(), args).await.unwrap_err();
    assert!(matches!(err, ToolError::ProtectedPath(_)), "{err:?}");
    assert_eq!(
        std::fs::read(dir.path().join("a.txt")).unwrap(),
        b"shared\n"
    );
}

#[test]
fn the_tool_is_workspace_class_with_the_documented_schema() {
    let registry = create_tool_registry(Path::new("."));
    assert_eq!(
        registry.effect_class_of("insert_line"),
        Some(EffectClass::Workspace)
    );
    let tool = registry.get_tool("insert_line").unwrap();
    let def = serde_json::to_value(tool.definition()).unwrap();
    let function = &def["function"];
    assert_eq!(function["name"], "insert_line");
    let description = function["description"].as_str().unwrap();
    for needle in ["ADD", "edit_file", "CHANGE", "total lines + 1"] {
        assert!(description.contains(needle), "{needle}: {description}");
    }
    assert!(description.len() < 400, "{}", description.len());
    let props = function["parameters"]["properties"].as_object().unwrap();
    let mut keys: Vec<&String> = props.keys().collect();
    keys.sort();
    assert_eq!(keys, ["content", "line", "path"]);
    assert_eq!(
        function["parameters"]["required"],
        json!(["path", "line", "content"])
    );
}

#[test]
fn only_the_exact_name_on_the_card_grants_insert_line() {
    let dir = tempfile::tempdir().unwrap();
    let exact = registry(dir.path(), &["read_file", "insert_line"], &["**"]);
    assert_eq!(names(&exact), ["insert_line", "read_file"]);
    let writer = registry(dir.path(), &["read_file", "write_file"], &["**"]);
    assert_eq!(names(&writer), ["edit_file", "read_file", "write_file"]);
    for pattern in ["*", "insert_*", "*_line", "[i]nsert_line"] {
        let scoped = registry(dir.path(), &[pattern], &["**"]);
        assert!(scoped.get_tool("insert_line").is_none(), "{pattern}");
    }
}

#[test]
fn insert_line_is_dropped_above_the_effect_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let mut card = identity(&["read_file", "insert_line"], &["**"]);
    card.scope.max_effect = EffectClass::None;
    let scoped = create_tool_registry_for(dir.path(), &card).unwrap();
    assert_eq!(names(&scoped), ["read_file"]);
}

proptest! {
    #[test]
    fn every_existing_line_survives_in_order(
        lines in proptest::collection::vec("[a-z ]{0,8}", 0..8),
        added in proptest::collection::vec("[A-Z]{1,5}", 1..4),
        place in 0usize..9,
        crlf in any::<bool>(),
        terminated in any::<bool>(),
    ) {
        let ending = if crlf { "\r\n" } else { "\n" };
        let mut before = lines.join(ending);
        if terminated && !lines.is_empty() {
            before.push_str(ending);
        }
        let total = before.lines().count();
        let line = place % (total + 1) + 1;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let after = runtime.block_on(inserted(&before, line as u64, &added.join("\n")));
        let old: Vec<&str> = before.lines().collect();
        let new: Vec<&str> = after.lines().collect();
        let mut expected = old[..line - 1].to_vec();
        expected.extend(added.iter().map(String::as_str));
        expected.extend_from_slice(&old[line - 1..]);
        prop_assert_eq!(new, expected);
        prop_assert!(after.len() >= before.len());
    }
}

#[tokio::test]
async fn a_literal_backslash_n_outside_a_quoted_string_is_refused() {
    for content in [
        r#"#![forbid(unsafe_code)]\n#[cfg(feature = "cli")]"#,
        r"#![forbid(unsafe_code)]\n",
        r"mod a;\r\nmod b;",
        r#"let a = "x";\nlet b = "y";"#,
        r#"#[cfg(feature = \"cli\")]\nfn main() {}"#,
        r#"let q = '"'; a\nb"#,
        r#"let q = '\"'; a\nb"#,
        r#"é("é")é\n"#,
    ] {
        let args = json!({"path": "a.rs", "line": 1, "content": content});
        let message = refused(b"1\n", args).await;
        for needle in [
            "content",
            "literal backslash-n",
            "Nothing was written",
            "real line breaks",
        ] {
            assert!(message.contains(needle), "{content} {needle}: {message}");
        }
    }
}

#[tokio::test]
async fn legitimate_backslash_n_content_is_written_unchanged() {
    for content in [
        r#"println!("a\n");"#,
        r#"let s = "line\nline";"#,
        r#"let s = "say \"hi\"\n";"#,
        r"let c = '\n';",
        r"let b = text.split(b'\n');",
        r#"if c == '"' { s.push_str("\n"); }"#,
        r"let path = a\\nb;",
        r#"let open = "unterminated\n"#,
        r"trailing backslash \",
        "real\nbreak then \\n",
    ] {
        assert_eq!(
            inserted("", 1, content).await,
            format!("{content}\n"),
            "{content}"
        );
    }
}
