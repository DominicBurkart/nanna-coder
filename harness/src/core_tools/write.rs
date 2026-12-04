use super::{error_outcome, io_outcome};
use crate::effects::EffectClass;
use crate::protected::ProtectedPaths;
use crate::scope::PathScope;
use crate::tool_contract::{ErrorCode, ToolOutcome, TypedTool};
use crate::tools::{reject_hardlinked, resolve_write_target};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteFileArgs {
    #[schemars(description = "Path of the file, relative to the workspace root")]
    pub path: String,
    #[schemars(description = "Complete file content")]
    pub content: String,
    #[schemars(description = "Replace the file if it already exists (default false)")]
    #[serde(default)]
    pub overwrite: bool,
    #[schemars(
        description = "Confirm that overwriting a large existing file with much shorter content is intended (default false)"
    )]
    #[serde(default)]
    pub allow_shrink: bool,
}

const SHRINK_GUARD_MIN_BYTES: usize = 1024;

fn diff_stat(before: &str, after: &str) -> String {
    let mut unmatched: HashMap<&str, usize> = HashMap::new();
    for line in before.lines() {
        *unmatched.entry(line).or_default() += 1;
    }
    let mut added = 0;
    for line in after.lines() {
        match unmatched.get_mut(line) {
            Some(count) if *count > 0 => *count -= 1,
            _ => added += 1,
        }
    }
    let removed: usize = unmatched.values().sum();
    if added == 0 && removed == 0 && before != after {
        return "+0 -0 lines (order or line endings changed)".to_string();
    }
    format!("+{added} -{removed} lines")
}

pub struct WriteFile {
    root: PathBuf,
    scope: Option<PathScope>,
    protected: ProtectedPaths,
}

impl WriteFile {
    pub fn new(root: PathBuf, scope: Option<PathScope>, protected: ProtectedPaths) -> Self {
        Self {
            root,
            scope,
            protected,
        }
    }
}

fn line_count(text: &str) -> usize {
    text.lines().count()
}

fn exists_failure(path: &str) -> ToolOutcome {
    ToolOutcome::failure(ErrorCode::FileExists, format!("{path} already exists"))
        .with_hint("use replace to change part of an existing file")
}

#[async_trait]
impl TypedTool for WriteFile {
    type Args = WriteFileArgs;

    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Create a new file with the given content, creating parent directories. Fails if the file exists unless overwrite is true, and the content must then be the complete new file; to change part of an existing file use replace. Overwriting a large file with much shorter content is refused unless allow_shrink is true."
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    async fn run(&self, args: WriteFileArgs) -> ToolOutcome {
        let path = Path::new(&args.path);
        let safe = match resolve_write_target(
            self.scope.as_ref(),
            &self.protected,
            "write_file",
            path,
            &self.root,
        ) {
            Ok(safe) => safe,
            Err(error) => return error_outcome(error, &self.root, &args.path),
        };
        let existing = match std::fs::metadata(&safe) {
            Ok(metadata) if metadata.is_dir() => {
                return ToolOutcome::failure(
                    ErrorCode::InvalidArgs,
                    format!("{} is a directory, not a file", args.path),
                )
                .with_hint("use list_directory to see its entries")
            }
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return io_outcome(&error, &args.path),
        };
        if existing && !args.overwrite {
            return exists_failure(&args.path);
        }
        if let Some(parent) = safe.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                return io_outcome(&error, &args.path);
            }
        }
        let bytes_after = args.content.len();
        let lines_after = line_count(&args.content);
        if !existing {
            let created = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&safe);
            let mut file = match created {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return exists_failure(&args.path)
                }
                Err(error) => return io_outcome(&error, &args.path),
            };
            if let Err(error) = file.write_all(args.content.as_bytes()) {
                return io_outcome(&error, &args.path);
            }
            return ToolOutcome::success(json!({
                "path": args.path,
                "created": true,
                "bytes": bytes_after,
                "lines": lines_after,
            }));
        }
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&safe)
        {
            Ok(file) => file,
            Err(error) => return io_outcome(&error, &args.path),
        };
        if let Err(error) = reject_hardlinked(&file, path) {
            return ToolOutcome::from(&error);
        }
        let mut before = Vec::new();
        if let Err(error) = std::io::Read::read_to_end(&mut file, &mut before) {
            return io_outcome(&error, &args.path);
        }
        let lines_before = line_count(&String::from_utf8_lossy(&before));
        if !args.allow_shrink
            && before.len() >= SHRINK_GUARD_MIN_BYTES
            && bytes_after.saturating_mul(2) < before.len()
        {
            return ToolOutcome::failure(
                ErrorCode::InvalidArgs,
                format!(
                    "refusing to overwrite {}: it would shrink from {} bytes ({} lines) to {} bytes ({} lines) and the file was not changed",
                    args.path,
                    before.len(),
                    lines_before,
                    bytes_after,
                    lines_after
                ),
            )
            .with_hint(
                "write_file replaces the whole file, so content must be the complete new file; to change part of it use replace, or pass allow_shrink true if the shrink is intended",
            );
        }
        let written = file
            .set_len(0)
            .and_then(|_| std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)))
            .and_then(|_| file.write_all(args.content.as_bytes()));
        if let Err(error) = written {
            return io_outcome(&error, &args.path);
        }
        ToolOutcome::success(json!({
            "path": args.path,
            "created": false,
            "bytes": bytes_after,
            "lines": lines_after,
            "bytes_before": before.len(),
            "lines_before": lines_before,
            "bytes_after": bytes_after,
            "lines_after": lines_after,
            "diff_stat": diff_stat(&String::from_utf8_lossy(&before), &args.content),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protected::ProtectedPaths;
    use crate::scope::PathScope;
    use crate::tool_contract::Typed;
    use crate::tools::Tool;
    use serde_json::{json, Value};
    use tempfile::TempDir;

    fn tool(dir: &TempDir, scope: Option<PathScope>) -> Typed<WriteFile> {
        Typed(WriteFile::new(
            dir.path().to_path_buf(),
            scope,
            ProtectedPaths::for_repo(dir.path()),
        ))
    }

    async fn run(tool: &Typed<WriteFile>, args: Value) -> Value {
        tool.execute(args).await.unwrap()
    }

    #[tokio::test]
    async fn creates_a_new_file_and_its_parent_directories() {
        let dir = TempDir::new().unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a/b/c.txt", "content": "hello\nworld\n"}),
        )
        .await;

        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["created"], true);
        assert_eq!(result["data"]["bytes"], 12);
        assert_eq!(result["data"]["lines"], 2);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/b/c.txt")).unwrap(),
            "hello\nworld\n"
        );
    }

    #[tokio::test]
    async fn refuses_to_overwrite_an_existing_file_by_default() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "keep").unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "clobber"}),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error_code"], "file_exists");
        assert!(result["hint"]
            .as_str()
            .unwrap()
            .contains("use replace to change part of an existing file"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "keep"
        );
    }

    #[tokio::test]
    async fn overwrite_true_replaces_and_records_before_and_after() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "x\n", "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["created"], false);
        assert_eq!(result["data"]["bytes_before"], 14);
        assert_eq!(result["data"]["lines_before"], 3);
        assert_eq!(result["data"]["bytes_after"], 2);
        assert_eq!(result["data"]["lines_after"], 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "x\n"
        );
    }

    fn big_file(dir: &TempDir, name: &str, lines: usize) -> String {
        let body: String = (0..lines).map(|i| format!("line number {i}\n")).collect();
        std::fs::write(dir.path().join(name), &body).unwrap();
        body
    }

    #[tokio::test]
    async fn overwrite_that_shrinks_a_large_file_is_refused_and_leaves_it_intact() {
        let dir = TempDir::new().unwrap();
        let body = big_file(&dir, "big.txt", 400);

        let result = run(
            &tool(&dir, None),
            json!({"path": "big.txt", "content": "fragment\n", "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error_code"], "invalid_args");
        let message = result["message"].as_str().unwrap();
        assert!(message.contains(&body.len().to_string()), "{message}");
        assert!(message.contains("400"), "{message}");
        let hint = result["hint"].as_str().unwrap();
        assert!(
            hint.contains("replace") && hint.contains("allow_shrink"),
            "{hint}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("big.txt")).unwrap(),
            body
        );
    }

    #[tokio::test]
    async fn allow_shrink_confirms_a_large_shrink() {
        let dir = TempDir::new().unwrap();
        big_file(&dir, "big.txt", 400);

        let result = run(
            &tool(&dir, None),
            json!({"path": "big.txt", "content": "x\n", "overwrite": true, "allow_shrink": true}),
        )
        .await;

        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["lines_before"], 400);
        assert_eq!(result["data"]["lines_after"], 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("big.txt")).unwrap(),
            "x\n"
        );
    }

    #[tokio::test]
    async fn overwrite_of_a_large_file_without_a_big_shrink_succeeds() {
        let dir = TempDir::new().unwrap();
        let body = big_file(&dir, "big.txt", 400);
        let edited = body.replacen("line number 5\n", "line number five\n", 1);

        let result = run(
            &tool(&dir, None),
            json!({"path": "big.txt", "content": edited, "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], true);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("big.txt")).unwrap(),
            edited
        );
    }

    #[tokio::test]
    async fn shrinking_a_small_file_needs_no_confirmation() {
        let dir = TempDir::new().unwrap();
        big_file(&dir, "small.txt", 20);

        let result = run(
            &tool(&dir, None),
            json!({"path": "small.txt", "content": "x\n", "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], true);
    }

    #[tokio::test]
    async fn an_overwrite_result_carries_a_diff_stat() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "one\nTWO\nthree\nfour\nfive\n", "overwrite": true}),
        )
        .await;

        assert_eq!(result["data"]["diff_stat"], "+2 -1 lines");
    }

    #[tokio::test]
    async fn an_identical_overwrite_has_an_empty_diff_stat() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "one\ntwo\n", "overwrite": true}),
        )
        .await;

        assert_eq!(result["data"]["diff_stat"], "+0 -0 lines");
    }

    #[tokio::test]
    async fn a_reorder_or_line_ending_change_does_not_read_as_no_change() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();

        let reordered = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "two\none\n", "overwrite": true}),
        )
        .await;
        let crlf = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "two\r\none\r\n", "overwrite": true}),
        )
        .await;

        for result in [reordered, crlf] {
            let stat = result["data"]["diff_stat"].as_str().unwrap();
            assert!(stat.starts_with("+0 -0 lines"), "{stat}");
            assert!(stat.contains("order or line endings"), "{stat}");
        }
    }

    #[tokio::test]
    async fn the_refusal_at_exactly_half_size_is_not_triggered() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a".repeat(2048)).unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "a".repeat(1024), "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], true);
    }

    #[tokio::test]
    async fn a_file_just_under_the_size_floor_is_not_guarded() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a".repeat(1023)).unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "", "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], true);
    }

    #[test]
    fn schema_documents_allow_shrink() {
        let schema = serde_json::to_string(&schemars::schema_for!(WriteFileArgs)).unwrap();
        assert!(schema.contains("allow_shrink"));
    }

    #[tokio::test]
    async fn overwrite_false_explicit_still_refuses() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "keep").unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "x", "overwrite": false}),
        )
        .await;

        assert_eq!(result["error_code"], "file_exists");
    }

    #[tokio::test]
    async fn writing_over_a_directory_fails_without_panicking() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "sub", "content": "x", "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], false);
    }

    #[tokio::test]
    async fn protected_paths_are_denied() {
        let dir = TempDir::new().unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": ".github/workflows/ci.yml", "content": "x"}),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error_code"], "denied");
        assert!(!dir.path().join(".github").exists());
    }

    #[tokio::test]
    async fn write_scope_denies_paths_outside_scope_paths() {
        let dir = TempDir::new().unwrap();
        let scope = PathScope::new("t", &["src/**".to_string()], None).unwrap();
        let tool = tool(&dir, Some(scope));

        let allowed = run(&tool, json!({"path": "src/a.rs", "content": "x"})).await;
        let denied = run(&tool, json!({"path": "docs/a.md", "content": "x"})).await;

        assert_eq!(allowed["ok"], true);
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["error_code"], "out_of_scope");
    }

    #[tokio::test]
    async fn a_path_outside_the_workspace_is_refused() {
        let dir = TempDir::new().unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "../escape.txt", "content": "x"}),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error_code"], "out_of_scope");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hardlinked_file_is_not_written_through() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "shared").unwrap();
        std::fs::hard_link(dir.path().join("a.txt"), dir.path().join("b.txt")).unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "b.txt", "content": "x", "overwrite": true}),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error_code"], "denied");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "shared"
        );
    }

    #[tokio::test]
    async fn an_unknown_argument_is_rejected_by_name() {
        let dir = TempDir::new().unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a", "content": "x", "force": true}),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(result["error_code"], "invalid_args");
        assert!(result["message"].as_str().unwrap().contains("force"));
    }

    #[test]
    fn the_effect_class_is_workspace() {
        let tool = Typed(WriteFile::new(
            std::path::PathBuf::from("."),
            None,
            ProtectedPaths::for_repo(std::path::Path::new(".")),
        ));

        assert_eq!(tool.effect_class(), crate::effects::EffectClass::Workspace);
    }

    #[cfg(unix)]
    fn restrict(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_path_through_a_file_is_an_io_failure_and_changes_nothing() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "keep").unwrap();

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt/b.txt", "content": "x"}),
        )
        .await;

        assert_eq!(result["ok"], false);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_that_cannot_be_written_is_an_io_failure() {
        if running_as_root() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        restrict(&locked, 0o500);

        let nested = run(
            &tool(&dir, None),
            json!({"path": "locked/sub/new.txt", "content": "x"}),
        )
        .await;
        let direct = run(
            &tool(&dir, None),
            json!({"path": "locked/new.txt", "content": "x"}),
        )
        .await;
        restrict(&locked, 0o700);

        assert_eq!(nested["ok"], false);
        assert_eq!(direct["ok"], false);
        assert!(!locked.join("new.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_existing_file_that_cannot_be_opened_for_writing_is_an_io_failure() {
        if running_as_root() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "keep").unwrap();
        restrict(&file, 0o400);

        let result = run(
            &tool(&dir, None),
            json!({"path": "a.txt", "content": "x", "overwrite": true}),
        )
        .await;
        restrict(&file, 0o600);

        assert_eq!(result["ok"], false);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    }
}
