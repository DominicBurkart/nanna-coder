use crate::tool_contract::{ErrorCode, ToolOutcome};
use crate::tools::ToolError;
use std::path::{Component, Path};

pub mod finish;
pub mod grep;
pub mod list;
pub mod read;

pub(crate) const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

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
        return ToolOutcome::failure(ErrorCode::NotFound, format!("{path} does not exist"))
            .with_hint("use list_directory to see what exists");
    }
    ToolOutcome::from(&error)
}

pub(crate) trait FileOps: Send + Sync {
    fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata>;
}

pub(crate) struct RealFileOps;

impl FileOps for RealFileOps {
    fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
        std::fs::metadata(path)
    }
}

pub(crate) fn real_ops() -> std::sync::Arc<dyn FileOps> {
    std::sync::Arc::new(RealFileOps)
}

#[cfg(test)]
pub(crate) mod test_ops {
    use super::*;

    pub(crate) struct FailingOps {
        fail: &'static str,
    }

    impl FailingOps {
        pub(crate) fn at(fail: &'static str) -> std::sync::Arc<dyn FileOps> {
            std::sync::Arc::new(Self { fail })
        }

        fn refuse(&self, step: &str) -> std::io::Result<()> {
            if self.fail == step {
                Err(std::io::Error::other(format!("{step} refused")))
            } else {
                Ok(())
            }
        }
    }

    impl FileOps for FailingOps {
        fn metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
            self.refuse("metadata")?;
            std::fs::metadata(path)
        }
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
