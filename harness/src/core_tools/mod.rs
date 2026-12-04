use crate::protected::ProtectedPaths;
use crate::scope::PathScope;
use crate::tool_contract::{ErrorCode, FinishSlot, ToolOutcome, Typed};
use crate::tools::{Tool, ToolError};
use std::path::{Component, Path};

pub mod ast_grep;
pub mod finish;
pub mod grep;
pub mod list;
pub mod read;
pub mod replace;
pub mod write;

pub(crate) const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

const CORE_TOOL_NAMES: &[&str] = &[
    "read_file",
    "write_file",
    "replace",
    "grep",
    "list_directory",
    "ast_grep",
    "finish",
];

pub fn core_tool_names() -> &'static [&'static str] {
    CORE_TOOL_NAMES
}

pub fn build_core_tool(
    name: &str,
    root: &Path,
    scope: Option<PathScope>,
    protected: ProtectedPaths,
    finish: FinishSlot,
) -> Option<Box<dyn Tool>> {
    let root = root.to_path_buf();
    let tool: Box<dyn Tool> = match name {
        "read_file" => Box::new(Typed(read::ReadFileTool::new(root, scope))),
        "write_file" => Box::new(Typed(write::WriteFile::new(root, scope, protected))),
        "replace" => Box::new(Typed(replace::ReplaceTool::new(root, scope, protected))),
        "grep" => Box::new(Typed(grep::GrepTool::new(root, scope))),
        "list_directory" => Box::new(Typed(list::ListDirectoryTool::new(root, scope))),
        "ast_grep" => Box::new(Typed(ast_grep::AstGrepTool::new(root, scope))),
        "finish" => Box::new(Typed(finish::FinishTool::new(finish))),
        _ => return None,
    };
    Some(tool)
}

pub(crate) fn error_outcome(error: ToolError, root: &Path, path: &str) -> ToolOutcome {
    let candidate = Path::new(path);
    let escapes = candidate.is_absolute()
        || candidate
            .components()
            .any(|part| matches!(part, Component::ParentDir));
    if matches!(error, ToolError::PathSecurityViolation { .. })
        && !escapes
        && !root.join(candidate).exists()
    {
        let nearest = nearest_existing_dir(root, candidate);
        return ToolOutcome::failure(ErrorCode::NotFound, format!("{path} does not exist")).with_hint(
            format!(
                "use list_directory on `{nearest}` to see what exists, or grep to find the file by content"
            ),
        );
    }
    ToolOutcome::from(&error)
}

fn nearest_existing_dir(root: &Path, candidate: &Path) -> String {
    let (mut ancestor, _) = crate::scope::existing_ancestor(&root.join(candidate));
    while !ancestor.is_dir() && ancestor.pop() {}
    let relative = ancestor.strip_prefix(root).unwrap_or(Path::new(""));
    let hint: Vec<_> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    if hint.is_empty() {
        ".".to_string()
    } else {
        hint.join("/")
    }
}

pub(crate) fn io_outcome(error: &std::io::Error, path: &str) -> ToolOutcome {
    ToolOutcome::failure(ErrorCode::Io, format!("{path}: {error}"))
}

pub(crate) fn read_text(file: &mut std::fs::File, path: &str) -> Result<String, ToolOutcome> {
    let mut bytes = Vec::new();
    if let Err(error) = std::io::Read::read_to_end(file, &mut bytes) {
        return Err(io_outcome(&error, path));
    }
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(text),
        _ => Err(ToolOutcome::failure(
            ErrorCode::InvalidArgs,
            format!("{path} is a binary file or not valid UTF-8 text"),
        )),
    }
}

pub(crate) fn too_large(path: &str) -> ToolOutcome {
    ToolOutcome::failure(
        ErrorCode::InvalidArgs,
        format!(
            "{path} is too large (limit {} MiB)",
            MAX_FILE_BYTES / (1024 * 1024)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_contract::FinishSlot;
    use serde_json::json;

    fn build(name: &str) -> Option<Box<dyn Tool>> {
        build_core_tool(
            name,
            Path::new("."),
            None,
            ProtectedPaths::for_repo(Path::new(".")),
            FinishSlot::default(),
        )
    }

    #[test]
    fn every_core_tool_name_builds_a_tool_with_that_name() {
        for name in core_tool_names() {
            let tool = build(name).unwrap_or_else(|| panic!("{name} did not build"));
            assert_eq!(tool.name(), *name);
            assert_eq!(tool.definition().function.name, *name);
        }
    }

    #[test]
    fn a_missing_path_hint_names_the_nearest_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("pkg/sub")).unwrap();
        let missing = ToolError::PathSecurityViolation {
            message: "x".into(),
        };
        let outcome = error_outcome(missing, dir.path(), "pkg/sub/nope/deep.py");
        let hint = outcome.hint.unwrap();
        assert!(hint.contains("pkg/sub"), "{hint}");
        assert!(hint.contains("list_directory"), "{hint}");
    }

    #[test]
    fn a_missing_path_under_a_file_names_the_enclosing_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("pkg")).unwrap();
        std::fs::write(dir.path().join("pkg/mod.py"), "x").unwrap();
        let error = ToolError::PathSecurityViolation {
            message: "x".into(),
        };
        let hint = error_outcome(error, dir.path(), "pkg/mod.py/inner.py")
            .hint
            .unwrap();
        assert!(hint.contains("`pkg`"), "{hint}");
        assert!(hint.contains("grep"), "{hint}");
    }

    #[test]
    fn an_unknown_name_builds_nothing() {
        assert!(build("edit_file").is_none());
    }

    #[test]
    fn the_core_names_are_the_seven_contracted_tools() {
        assert_eq!(
            core_tool_names(),
            [
                "read_file",
                "write_file",
                "replace",
                "grep",
                "list_directory",
                "ast_grep",
                "finish"
            ]
        );
    }

    #[test]
    fn every_core_tool_publishes_a_strict_raw_schema() {
        for name in core_tool_names() {
            let schema = build(name)
                .unwrap()
                .definition()
                .function
                .raw_parameters
                .unwrap_or_else(|| panic!("{name} has no raw schema"));
            assert_eq!(schema["type"], "object", "{name}");
            assert_eq!(schema["additionalProperties"], json!(false), "{name}");
        }
    }

    #[test]
    fn mutating_tools_declare_the_workspace_effect_and_the_rest_none() {
        use crate::effects::EffectClass;
        for name in core_tool_names() {
            let expected = match *name {
                "write_file" | "replace" => EffectClass::Workspace,
                _ => EffectClass::None,
            };
            assert_eq!(build(name).unwrap().effect_class(), expected, "{name}");
        }
    }

    #[test]
    fn a_missing_relative_path_reads_as_not_found() {
        let dir = tempfile::TempDir::new().unwrap();

        let outcome = error_outcome(
            ToolError::PathSecurityViolation {
                message: "x".to_string(),
            },
            dir.path(),
            "gone.txt",
        );

        assert_eq!(outcome.error_code, Some(ErrorCode::NotFound));
    }

    #[test]
    fn a_missing_path_that_climbs_out_is_still_out_of_scope() {
        let dir = tempfile::TempDir::new().unwrap();

        let outcome = error_outcome(
            ToolError::PathSecurityViolation {
                message: "x".to_string(),
            },
            dir.path(),
            "../gone",
        );

        assert_eq!(outcome.error_code, Some(ErrorCode::OutOfScope));
    }

    #[test]
    fn a_read_that_fails_is_an_io_outcome_and_invalid_text_is_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            let mut directory = std::fs::File::open(dir.path()).unwrap();
            assert!(read_text(&mut directory, "dir").is_err());
        }
        let file = dir.path().join("bin");
        std::fs::write(&file, [0xff, 0xfe, 0x00]).unwrap();
        let mut binary = std::fs::File::open(&file).unwrap();
        assert!(read_text(&mut binary, "bin").is_err());
        let outcome = io_outcome(&std::io::Error::other("boom"), "p");
        assert!(!outcome.ok);
    }
}
