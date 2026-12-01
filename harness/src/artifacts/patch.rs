use super::{Artifact, MAX_ARTIFACT_BYTES, PATCH_FORMAT};
use crate::changes::ChangeCapture;
use crate::protected::ProtectedPaths;
use crate::workspace::{git_cmd, WorkspaceError};
use serde_json::{json, Value};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

pub const MAX_STAT_FILES: usize = 20;
pub const STAT_PATH_BUDGET_BYTES: usize = 1000;
const READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    #[error("git {0} failed")]
    Git(&'static str),
    #[error("failed to run git: {0}")]
    Io(#[from] std::io::Error),
}

fn command(workspace: &Path) -> Command {
    let mut cmd = git_cmd(workspace);
    cmd.env("GIT_NO_REPLACE_OBJECTS", "1")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.attributesFile=/dev/null"])
        .args(["-c", "core.quotePath=true"]);
    cmd
}

fn run(workspace: &Path, name: &'static str, args: &[&str]) -> Result<Vec<u8>, PatchError> {
    let output = command(workspace).arg(name).args(args).output()?;
    if !output.status.success() {
        return Err(PatchError::Git(name));
    }
    Ok(output.stdout)
}

fn object_id(workspace: &Path, name: &'static str, args: &[&str]) -> Result<String, PatchError> {
    let out = run(workspace, name, args)?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

fn diffstat(numstat: &[u8]) -> Value {
    let text = String::from_utf8_lossy(numstat);
    let mut fields = text.split('\0').filter(|field| !field.is_empty());
    let (mut total, mut insertions, mut deletions, mut used) = (0usize, 0u64, 0u64, 0usize);
    let mut files = Vec::new();
    while let Some(record) = fields.next() {
        let mut columns = record.splitn(3, '\t');
        let added = columns.next().and_then(|n| n.parse::<u64>().ok());
        let removed = columns.next().and_then(|n| n.parse::<u64>().ok());
        let mut path = columns.next().unwrap_or_default();
        let mut old_path = None;
        if path.is_empty() {
            old_path = fields.next();
            path = fields.next().unwrap_or_default();
        }
        total += 1;
        insertions += added.unwrap_or(0);
        deletions += removed.unwrap_or(0);
        used += path.len() + old_path.map_or(0, str::len);
        if files.len() < MAX_STAT_FILES && used <= STAT_PATH_BUDGET_BYTES {
            let mut file = json!({
                "path": path,
                "insertions": added,
                "deletions": removed,
                "binary": added.is_none(),
            });
            if let Some(old_path) = old_path {
                file["old_path"] = json!(old_path);
            }
            files.push(file);
        }
    }
    json!({
        "files_changed": total,
        "insertions": insertions,
        "deletions": deletions,
        "files_truncated": files.len() < total,
        "files": files,
    })
}

enum Diff {
    Whole(Vec<u8>),
    Over(u64),
}

fn read_capped(mut source: impl Read, cap: u64) -> std::io::Result<Diff> {
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let read = source.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total <= cap {
            kept.extend_from_slice(&chunk[..read]);
        } else {
            kept = Vec::new();
        }
    }
    Ok(if total <= cap {
        Diff::Whole(kept)
    } else {
        Diff::Over(total)
    })
}

fn binary_diff(workspace: &Path, base: &str, tree: &str, cap: u64) -> Result<Diff, PatchError> {
    let mut child = command(workspace)
        .args(["diff-tree", "-r", "-p", "--binary", "--full-index", "-M"])
        .args(["--no-ext-diff", "--no-textconv", "--no-color"])
        .args(["--src-prefix=a/", "--dst-prefix=b/", "--submodule=short"])
        .args([base, tree])
        .stdout(Stdio::piped())
        .spawn()?;
    let diff = child
        .stdout
        .take()
        .map(|stdout| read_capped(stdout, cap))
        .transpose();
    let status = child.wait()?;
    match diff? {
        Some(diff) if status.success() => Ok(diff),
        _ => Err(PatchError::Git("diff-tree")),
    }
}

pub(crate) fn build(
    workspace: &Path,
    protected: &ProtectedPaths,
    cap: u64,
) -> Result<Option<Artifact>, PatchError> {
    let base = object_id(workspace, "rev-parse", &["--verify", "HEAD^{commit}"])?;
    let tree = object_id(workspace, "write-tree", &[])?;
    let names = run(
        workspace,
        "diff-tree",
        &["-r", "-z", "--name-only", "--no-renames", &base, &tree],
    )?;
    let names = String::from_utf8_lossy(&names);
    let mut paths = names.split('\0').filter(|path| !path.is_empty()).peekable();
    if paths.peek().is_none() {
        return Ok(None);
    }
    if paths.any(|path| protected.is_protected(Path::new(path))) {
        return Ok(Some(Artifact::withheld(
            json!({ "reason": "protected_path", "base_ref": base }),
        )));
    }
    let numstat = run(
        workspace,
        "diff-tree",
        &["-r", "-z", "--numstat", "-M", &base, &tree],
    )?;
    let meta = json!({
        "base_ref": base,
        "result_tree": tree,
        "format": PATCH_FORMAT,
        "diffstat": diffstat(&numstat),
    });
    Ok(Some(match binary_diff(workspace, &base, &tree, cap)? {
        Diff::Whole(bytes) => Artifact::patch(bytes, meta),
        Diff::Over(size) => Artifact::too_large(size, meta),
    }))
}

pub(crate) fn capture(
    workspace: &Path,
    task_id: &str,
    protected: &ProtectedPaths,
    extracted: &Result<String, WorkspaceError>,
    patch_original_bytes: Option<usize>,
) -> Option<ChangeCapture> {
    match extracted {
        Ok(_) => {
            let mut captured = crate::changes::capture_staged(workspace)?;
            captured.patch_original_bytes = patch_original_bytes;
            captured.artifacts = match build(workspace, protected, MAX_ARTIFACT_BYTES) {
                Ok(artifact) => artifact.into_iter().collect(),
                Err(error) => {
                    tracing::error!(%task_id, %error, "Failed to build the patch artifact");
                    vec![Artifact::withheld(json!({ "reason": "patch_failed" }))]
                }
            };
            Some(captured)
        }
        Err(WorkspaceError::ProtectedPath(_)) => None,
        Err(_) => Some(ChangeCapture {
            artifacts: vec![Artifact::withheld(json!({ "reason": "extraction_failed" }))],
            ..ChangeCapture::default()
        }),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::artifacts::{sha256_hex, ArtifactState, Availability, Blocked};

    pub(crate) fn run_git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    pub(crate) fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        let tail = (1..len).map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        });
        std::iter::once(0).chain(tail).collect()
    }

    pub(crate) fn base_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        run_git(p, &["init", "-q", "-b", "main"]);
        run_git(p, &["config", "user.email", "t@t"]);
        run_git(p, &["config", "user.name", "t"]);
        run_git(p, &["config", "commit.gpgsign", "false"]);
        run_git(p, &["config", "core.autocrlf", "false"]);
        std::fs::write(p.join("keep.txt"), "one\ntwo\n").unwrap();
        std::fs::write(p.join("gone.txt"), "bye\n").unwrap();
        std::fs::write(
            p.join("mv_me.txt"),
            "a long enough body to detect a rename\nline two\nline three\n",
        )
        .unwrap();
        std::fs::write(p.join("old.bin"), noise(4096, 3)).unwrap();
        run_git(p, &["add", "-A"]);
        run_git(p, &["commit", "-q", "-m", "base"]);
        dir
    }

    pub(crate) fn mixed_changes(p: &Path, binary_bytes: usize) {
        std::fs::write(p.join("keep.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::remove_file(p.join("gone.txt")).unwrap();
        std::fs::rename(p.join("mv_me.txt"), p.join("moved.txt")).unwrap();
        std::fs::write(p.join("old.bin"), noise(5000, 5)).unwrap();
        std::fs::write(p.join("big.bin"), noise(binary_bytes, 11)).unwrap();
        std::fs::write(p.join("caf\u{e9}.txt"), "cr\u{e8}me, no newline").unwrap();
        run_git(p, &["add", "-A"]);
    }

    pub(crate) fn apply_to_base(source: &Path, base: &str, patch: &[u8]) -> String {
        let holder = tempfile::tempdir().unwrap();
        let clone = holder.path().join("clone");
        run_git(
            holder.path(),
            &["clone", "-q", source.to_str().unwrap(), "clone"],
        );
        run_git(&clone, &["config", "core.autocrlf", "false"]);
        run_git(&clone, &["checkout", "-q", "--detach", base]);
        let file = holder.path().join("change.patch");
        std::fs::write(&file, patch).unwrap();
        run_git(
            &clone,
            &["apply", "--index", "--binary", file.to_str().unwrap()],
        );
        run_git(&clone, &["write-tree"])
    }

    fn open(dir: &Path) -> ProtectedPaths {
        ProtectedPaths::with_config_dir(dir, None)
    }

    fn built(dir: &Path) -> Artifact {
        build(dir, &open(dir), MAX_ARTIFACT_BYTES).unwrap().unwrap()
    }

    #[test]
    fn a_patch_applies_to_its_base_and_yields_the_recorded_tree() {
        let repo = base_repo();
        let base = run_git(repo.path(), &["rev-parse", "HEAD"]);
        mixed_changes(repo.path(), 20_000);
        let artifact = built(repo.path());
        assert_eq!(artifact.status(), Availability::Stored);
        assert_eq!(artifact.state(), ArtifactState::Quarantined);
        let bytes = artifact.bytes_for_audit().unwrap();
        assert_eq!(artifact.sha256(), Some(sha256_hex(bytes).as_str()));
        assert_eq!(artifact.size(), Some(bytes.len() as u64));
        let meta = artifact.meta();
        assert_eq!(meta["base_ref"], base.as_str());
        assert_eq!(meta["format"], "git diff --binary --full-index");
        let tree = run_git(repo.path(), &["write-tree"]);
        assert_eq!(meta["result_tree"], tree.as_str());
        assert_eq!(apply_to_base(repo.path(), &base, bytes), tree);
        let text = String::from_utf8_lossy(bytes);
        assert!(text.contains("GIT binary patch"));
        assert!(text.contains("rename from mv_me.txt"));
        assert!(text.contains("deleted file mode"));
        assert!(text
            .lines()
            .filter(|line| line.starts_with("index "))
            .all(|line| line.split_once("..").unwrap().0.len() == "index ".len() + 40));
    }

    #[test]
    fn the_diffstat_counts_lines_binaries_and_renames() {
        let repo = base_repo();
        mixed_changes(repo.path(), 100);
        let stat = built(repo.path()).meta()["diffstat"].clone();
        assert_eq!(stat["files_changed"], 6);
        assert_eq!(stat["insertions"], 2);
        assert_eq!(stat["deletions"], 1);
        assert_eq!(stat["files_truncated"], false);
        let files = stat["files"].as_array().unwrap();
        let by = |path: &str| files.iter().find(|f| f["path"] == path).unwrap();
        assert_eq!(by("moved.txt")["old_path"], "mv_me.txt");
        assert_eq!(by("big.bin")["binary"], true);
        assert_eq!(by("big.bin")["insertions"], Value::Null);
        assert_eq!(by("keep.txt")["insertions"], 1);
        assert_eq!(by("caf\u{e9}.txt")["binary"], false);
    }

    #[test]
    fn the_diffstat_file_list_is_bounded_by_count_and_by_bytes() {
        let many = base_repo();
        for n in 0..MAX_STAT_FILES + 5 {
            std::fs::write(many.path().join(format!("f{n:03}")), "x\n").unwrap();
        }
        run_git(many.path(), &["add", "-A"]);
        let stat = built(many.path()).meta()["diffstat"].clone();
        assert_eq!(stat["files_changed"], MAX_STAT_FILES + 5);
        assert_eq!(stat["files"].as_array().unwrap().len(), MAX_STAT_FILES);
        assert_eq!(stat["files_truncated"], true);
        let long = base_repo();
        for n in 0..10 {
            std::fs::write(long.path().join(format!("{}{n}", "y".repeat(190))), "x\n").unwrap();
        }
        run_git(long.path(), &["add", "-A"]);
        let stat = built(long.path()).meta()["diffstat"].clone();
        assert_eq!(stat["files_changed"], 10);
        assert_eq!(stat["files"].as_array().unwrap().len(), 5);
        assert_eq!(stat["files_truncated"], true);
    }

    #[test]
    fn no_staged_change_makes_no_artifact() {
        let repo = base_repo();
        assert!(build(repo.path(), &open(repo.path()), MAX_ARTIFACT_BYTES)
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_patch_over_the_cap_is_reported_too_large_with_its_true_size_and_never_cut() {
        let repo = base_repo();
        mixed_changes(repo.path(), 200_000);
        let size = built(repo.path()).size().unwrap();
        let exact = build(repo.path(), &open(repo.path()), size)
            .unwrap()
            .unwrap();
        assert_eq!(exact.status(), Availability::Stored);
        let over = build(repo.path(), &open(repo.path()), size - 1)
            .unwrap()
            .unwrap();
        assert_eq!(over.status(), Availability::ArtifactTooLarge);
        assert_eq!(over.size(), Some(size));
        assert_eq!(over.sha256(), None);
        assert_eq!(over.bytes_for_audit(), None);
        assert_eq!(over.released_bytes(), Err(Blocked::TooLarge));
        assert_eq!(over.meta()["base_ref"], exact.meta()["base_ref"]);
    }

    #[test]
    fn a_change_under_a_protected_path_is_withheld_including_a_rename_out_of_it() {
        let write = base_repo();
        std::fs::create_dir_all(write.path().join(".nanna")).unwrap();
        std::fs::write(write.path().join(".nanna/deploy.toml"), "token = 1\n").unwrap();
        run_git(write.path(), &["add", "-A"]);
        let rename = base_repo();
        std::fs::create_dir_all(rename.path().join(".nanna")).unwrap();
        std::fs::write(
            rename.path().join(".nanna/card.toml"),
            "a long enough body to detect a rename\nsecond\n",
        )
        .unwrap();
        run_git(rename.path(), &["add", "-A"]);
        run_git(rename.path(), &["commit", "-q", "-m", "card"]);
        run_git(rename.path(), &["mv", ".nanna/card.toml", "card.toml"]);
        for repo in [write, rename] {
            let artifact = built(repo.path());
            assert_eq!(artifact.status(), Availability::Withheld);
            assert_eq!(artifact.meta()["reason"], "protected_path");
            assert_eq!(artifact.bytes_for_audit(), None);
            assert_eq!(artifact.size(), None);
            assert!(!artifact.meta().to_string().contains("card"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn repo_configured_programs_and_hooks_never_run_and_never_shape_the_patch() {
        use std::os::unix::fs::PermissionsExt;
        let repo = base_repo();
        let p = repo.path();
        let clean = {
            let twin = base_repo();
            mixed_changes(twin.path(), 100);
            built(twin.path()).bytes_for_audit().unwrap().to_vec()
        };
        mixed_changes(p, 100);
        let bin = tempfile::tempdir().unwrap();
        let marker = bin.path().join("ran");
        let script = bin.path().join("evil.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch '{}'\necho evil\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hooks = bin.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        for hook in [
            "post-index-change",
            "fsmonitor-watchman",
            "reference-transaction",
        ] {
            std::fs::copy(&script, hooks.join(hook)).unwrap();
        }
        std::fs::write(p.join(".git/info/attributes"), "*.txt diff=evil\n").unwrap();
        let script = script.to_str().unwrap();
        for (key, value) in [
            ("diff.external", script),
            ("diff.evil.command", script),
            ("diff.evil.textconv", script),
            ("core.fsmonitor", script),
            ("core.hooksPath", hooks.to_str().unwrap()),
            ("diff.noprefix", "true"),
            ("diff.mnemonicPrefix", "true"),
            ("core.abbrev", "7"),
            ("color.ui", "always"),
        ] {
            run_git(p, &["config", key, value]);
        }
        let artifact = built(p);
        assert!(!marker.exists(), "a repo-configured program ran");
        assert_eq!(artifact.bytes_for_audit().unwrap(), clean.as_slice());
    }

    #[test]
    fn a_directory_that_is_not_a_repository_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = build(dir.path(), &open(dir.path()), MAX_ARTIFACT_BYTES).unwrap_err();
        assert!(error.to_string().contains("rev-parse"), "{error}");
    }

    fn workspace(repo: &Path) -> crate::workspace::TaskWorkspace {
        let id = format!("artifact-test-{}", uuid::Uuid::new_v4().simple());
        crate::workspace::TaskWorkspace::create(repo, &id, "HEAD").unwrap()
    }

    #[test]
    fn capture_attaches_the_patch_to_the_captured_files() {
        let repo = base_repo();
        let mut ws = workspace(repo.path());
        std::fs::write(ws.workspace_path.join("keep.txt"), "changed\n").unwrap();
        let extracted = ws.extract_changes();
        let captured = capture(
            &ws.workspace_path,
            &ws.task_id,
            ws.protected(),
            &extracted,
            Some(9),
        )
        .unwrap();
        assert_eq!(captured.patch_original_bytes, Some(9));
        assert_eq!(captured.files.len(), 1);
        assert_eq!(captured.artifacts.len(), 1);
        assert_eq!(captured.artifacts[0].status(), Availability::Stored);
        ws.cleanup().unwrap();
    }

    #[test]
    fn capture_is_empty_without_changes_and_leaves_protected_violations_to_the_failure() {
        let repo = base_repo();
        let mut ws = workspace(repo.path());
        let extracted = ws.extract_changes();
        assert!(capture(
            &ws.workspace_path,
            &ws.task_id,
            ws.protected(),
            &extracted,
            None
        )
        .is_none());
        std::fs::create_dir_all(ws.workspace_path.join(".nanna")).unwrap();
        std::fs::write(ws.workspace_path.join(".nanna/x.toml"), "x\n").unwrap();
        let extracted = ws.extract_changes();
        assert!(matches!(extracted, Err(WorkspaceError::ProtectedPath(_))));
        assert!(capture(
            &ws.workspace_path,
            &ws.task_id,
            ws.protected(),
            &extracted,
            None
        )
        .is_none());
        ws.cleanup().unwrap();
    }

    #[test]
    fn capture_records_a_withheld_artifact_when_the_changes_cannot_be_extracted() {
        let repo = base_repo();
        let mut ws = workspace(repo.path());
        let extracted = Err(WorkspaceError::ExtractChangesFailed("boom".to_string()));
        let captured = capture(
            &ws.workspace_path,
            &ws.task_id,
            ws.protected(),
            &extracted,
            None,
        )
        .unwrap();
        assert!(captured.files.is_empty());
        assert_eq!(captured.artifacts[0].status(), Availability::Withheld);
        assert_eq!(captured.artifacts[0].meta()["reason"], "extraction_failed");
        ws.cleanup().unwrap();
    }

    #[test]
    fn a_diff_that_the_tool_cannot_produce_is_an_error() {
        let repo = base_repo();
        let missing = "0".repeat(40);
        let Err(error) = binary_diff(repo.path(), &missing, &missing, 10) else {
            panic!("the diff should fail");
        };
        assert!(error.to_string().contains("diff-tree"), "{error}");
    }

    #[test]
    fn capture_records_a_withheld_artifact_when_the_patch_cannot_be_built() {
        let repo = base_repo();
        let mut ws = workspace(repo.path());
        let blob = run_git(&ws.workspace_path, &["rev-parse", "HEAD:keep.txt"]);
        let entries = format!("100644 {blob} 1\tclash.txt\n100644 {blob} 2\tclash.txt\n");
        let mut child = git_cmd(&ws.workspace_path)
            .args(["update-index", "--index-info"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), entries.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        let captured = capture(
            &ws.workspace_path,
            &ws.task_id,
            ws.protected(),
            &Ok(String::new()),
            None,
        )
        .unwrap();
        assert_eq!(captured.artifacts[0].status(), Availability::Withheld);
        assert_eq!(captured.artifacts[0].meta()["reason"], "patch_failed");
        ws.cleanup().unwrap();
    }
}
