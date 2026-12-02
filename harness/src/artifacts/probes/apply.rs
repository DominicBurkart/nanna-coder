use super::parse::ParsedPatch;
use super::{Collector, Disposition, ProbeConfig, ProbeResult};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(10);
const ENV_ALLOWED: &[&str] = &["PATH"];

pub struct Base<'a> {
    pub source_repo: &'a Path,
    pub base_ref: &'a str,
    pub result_tree: &'a str,
}

struct Scratch(PathBuf);

impl Scratch {
    fn create(parent: Option<&Path>) -> std::io::Result<Self> {
        let parent = parent.map_or_else(std::env::temp_dir, Path::to_path_buf);
        let dir = parent.join(format!("nanna-audit-{}", uuid::Uuid::new_v4().simple()));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Timeout,
    Refused,
    Unavailable,
}

struct Git<'a> {
    bin: &'a Path,
    dir: &'a Path,
    objects: &'a Path,
    timeout: Duration,
}

fn scrubbed(git: &Path, dir: &Path, home: &Path, objects: Option<&Path>) -> Command {
    let mut cmd = Command::new(git);
    cmd.env_clear().current_dir(dir);
    for key in ENV_ALLOWED {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C");
    if let Some(objects) = objects {
        cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects);
    }
    cmd.args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.attributesFile=/dev/null"])
        .args(["-c", "core.autocrlf=false"])
        .args(["-c", "protocol.allow=never"])
        .args(["-c", "gc.auto=0"]);
    cmd
}

fn capture(source: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = source.take(MAX_OUTPUT_BYTES).read_to_end(&mut out);
        out
    })
}

fn execute(mut cmd: Command, stdin: Option<&[u8]>, timeout: Duration) -> Result<Vec<u8>, Failure> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| Failure::Unavailable)?;
    let writer = stdin.map(|bytes| {
        let mut pipe = child.stdin.take().expect("stdin was requested as a pipe");
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        })
    });
    let reader = capture(child.stdout.take().expect("stdout was requested as a pipe"));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Err(Failure::Timeout);
        }
        match child.try_wait().ok().flatten() {
            Some(status) => break Ok(status),
            None => std::thread::sleep(POLL),
        }
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let output = reader.join().unwrap_or_default();
    match status {
        Ok(status) if status.success() => Ok(output),
        Ok(_) => Err(Failure::Refused),
        Err(failure) => Err(failure),
    }
}

impl Git<'_> {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, Failure> {
        let mut cmd = scrubbed(self.bin, self.dir, self.dir, Some(self.objects));
        cmd.args(args);
        execute(cmd, stdin, self.timeout)
    }
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn objects_dir(repo: &Path) -> Option<PathBuf> {
    let inside = repo.join(".git").join("objects");
    let bare = repo.join("objects");
    [inside, bare].into_iter().find(|path| path.is_dir())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Raw {
    new_mode: String,
    status: char,
    path: String,
}

fn parse_raw(output: &[u8]) -> Option<Vec<Raw>> {
    let mut tokens = output.split(|b| *b == 0).filter(|token| !token.is_empty());
    let mut entries = Vec::new();
    while let Some(meta) = tokens.next() {
        let meta = std::str::from_utf8(meta).ok()?.strip_prefix(':')?;
        let fields: Vec<&str> = meta.split(' ').collect();
        let [_, new_mode, _, _, status] = fields.as_slice() else {
            return None;
        };
        let path = String::from_utf8_lossy(tokens.next()?).into_owned();
        entries.push(Raw {
            new_mode: (*new_mode).to_string(),
            status: status.chars().next()?,
            path,
        });
    }
    Some(entries)
}

fn agrees(raw: &[Raw], patch: &ParsedPatch<'_>) -> bool {
    let known: BTreeSet<&str> = patch
        .files
        .iter()
        .flat_map(|file| [file.old_path.as_str(), file.new_path.as_str()])
        .collect();
    raw.iter().all(|entry| {
        if !known.contains(entry.path.as_str()) {
            return false;
        }
        if entry.status == 'D' {
            return true;
        }
        patch
            .files
            .iter()
            .filter(|file| file.new_path == entry.path)
            .all(|file| {
                file.new_mode
                    .as_deref()
                    .is_none_or(|mode| mode == entry.new_mode)
            })
    })
}

fn settle(code: &'static str, failure: Failure) -> (Disposition, &'static str) {
    match failure {
        Failure::Timeout => (Disposition::Escalate, "apply_timeout"),
        Failure::Unavailable => (Disposition::Escalate, "apply_unavailable"),
        Failure::Refused => (Disposition::Reject, code),
    }
}

fn pair(apply: Collector, tree: Collector) -> Vec<ProbeResult> {
    vec![apply.done(), tree.done()]
}

fn blocked(disposition: Disposition, code: &'static str) -> Vec<ProbeResult> {
    let mut apply = Collector::new("apply");
    apply.fail(disposition, code, None, None);
    let mut tree = Collector::new("tree");
    tree.fail(disposition, "not_checked", None, None);
    pair(apply, tree)
}

pub fn run_apply(
    patch: &ParsedPatch<'_>,
    base: &Base<'_>,
    config: &ProbeConfig,
) -> Vec<ProbeResult> {
    if !is_object_id(base.base_ref) || !is_object_id(base.result_tree) {
        return blocked(Disposition::Reject, "object_id_invalid");
    }
    let Some(objects) = objects_dir(base.source_repo) else {
        return blocked(Disposition::Escalate, "base_unavailable");
    };
    let Ok(scratch) = Scratch::create(config.scratch_dir.as_deref()) else {
        return blocked(Disposition::Escalate, "apply_unavailable");
    };
    let git = Git {
        bin: &config.git,
        dir: &scratch.0,
        objects: &objects,
        timeout: config.apply_timeout,
    };
    let base_tree = format!("{}^{{tree}}", base.base_ref);
    let steps: [(&[&str], &'static str); 3] = [
        (&["init", "-q", "--template="], "apply_unavailable"),
        (&["cat-file", "-e", &base_tree], "base_unavailable"),
        (&["read-tree", &base_tree], "base_unavailable"),
    ];
    for (args, code) in steps {
        if let Err(failure) = git.run(args, None) {
            let (disposition, code) = match failure {
                Failure::Refused => (Disposition::Escalate, code),
                other => settle(code, other),
            };
            return blocked(disposition, code);
        }
    }
    let applied = git.run(
        &["apply", "--cached", "--binary", "--whitespace=nowarn", "-"],
        Some(patch.bytes),
    );
    if let Err(failure) = applied {
        let (disposition, code) = settle("patch_does_not_apply", failure);
        return blocked(disposition, code);
    }
    let actual = git
        .run(&["write-tree"], None)
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string());
    let raw = actual.as_deref().and_then(|written| {
        git.run(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--raw",
                "--no-renames",
                "--no-abbrev",
                &base_tree,
                written,
            ],
            None,
        )
        .ok()
        .and_then(|out| parse_raw(&out))
    });
    let (Some(actual), Some(raw)) = (actual, raw) else {
        return blocked(Disposition::Escalate, "apply_unavailable");
    };
    let mut tree = Collector::new("tree");
    if actual != base.result_tree {
        tree.fail(Disposition::Reject, "tree_mismatch", None, None);
    }
    if !agrees(&raw, patch) {
        tree.fail(Disposition::Reject, "parser_disagreement", None, None);
    }
    pair(Collector::new("apply"), tree)
}

#[cfg(test)]
mod tests {
    use super::super::parse::{parse, tests::added_file};
    use super::super::{Outcome, ProbeConfig};
    use super::*;
    use crate::artifacts::patch_tests::{base_repo, mixed_changes, run_git};
    use crate::artifacts::{Artifact, MAX_ARTIFACT_BYTES};
    use crate::protected::ProtectedPaths;

    const REJECT: Outcome = Outcome::Fail(Disposition::Reject);
    const ESCALATE: Outcome = Outcome::Fail(Disposition::Escalate);

    struct Built {
        repo: tempfile::TempDir,
        artifact: Artifact,
        base: String,
        tree: String,
    }

    fn built() -> Built {
        let repo = base_repo();
        let base = run_git(repo.path(), &["rev-parse", "HEAD"]);
        mixed_changes(repo.path(), 20_000);
        let tree = run_git(repo.path(), &["write-tree"]);
        let protected = ProtectedPaths::with_config_dir(repo.path(), None);
        let artifact = crate::artifacts::patch::build(repo.path(), &protected, MAX_ARTIFACT_BYTES)
            .unwrap()
            .unwrap();
        Built {
            repo,
            artifact,
            base,
            tree,
        }
    }

    fn config(scratch: &Path) -> ProbeConfig {
        ProbeConfig {
            scratch_dir: Some(scratch.to_path_buf()),
            ..ProbeConfig::default()
        }
    }

    fn check(built: &Built, base: &str, tree: &str, config: &ProbeConfig) -> Vec<ProbeResult> {
        let bytes = built.artifact.bytes_for_audit().unwrap();
        let parsed = parse(bytes).unwrap();
        run_apply(
            &parsed,
            &Base {
                source_repo: built.repo.path(),
                base_ref: base,
                result_tree: tree,
            },
            config,
        )
    }

    fn outcomes(results: &[ProbeResult]) -> (Outcome, Outcome) {
        (results[0].outcome, results[1].outcome)
    }

    fn codes(results: &[ProbeResult]) -> Vec<&'static str> {
        results
            .iter()
            .flat_map(|r| r.findings.iter().map(|f| f.code))
            .collect()
    }

    #[test]
    fn a_genuine_patch_applies_to_its_base_and_yields_the_recorded_tree() {
        let built = built();
        let scratch = tempfile::tempdir().unwrap();
        let results = check(&built, &built.base, &built.tree, &config(scratch.path()));
        assert_eq!(
            outcomes(&results),
            (Outcome::Pass, Outcome::Pass),
            "{results:?}"
        );
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_result_tree_that_differs_from_the_manifest_is_rejected() {
        let built = built();
        let scratch = tempfile::tempdir().unwrap();
        let wrong = "1".repeat(40);
        let results = check(&built, &built.base, &wrong, &config(scratch.path()));
        assert_eq!(outcomes(&results).1, REJECT);
        assert!(codes(&results).contains(&"tree_mismatch"), "{results:?}");
    }

    #[test]
    fn a_patch_that_does_not_apply_to_the_stated_base_is_rejected() {
        let built = built();
        run_git(built.repo.path(), &["config", "user.email", "t@t"]);
        std::fs::write(built.repo.path().join("keep.txt"), "different\n").unwrap();
        run_git(built.repo.path(), &["add", "keep.txt"]);
        run_git(
            built.repo.path(),
            &["commit", "-q", "-m", "second", "--no-verify"],
        );
        let newer = run_git(built.repo.path(), &["rev-parse", "HEAD"]);
        let scratch = tempfile::tempdir().unwrap();
        let results = check(&built, &newer, &built.tree, &config(scratch.path()));
        assert_eq!(outcomes(&results), (REJECT, REJECT));
        assert_eq!(codes(&results), ["patch_does_not_apply", "not_checked"]);
    }

    #[test]
    fn malformed_object_ids_never_reach_git() {
        let built = built();
        let scratch = tempfile::tempdir().unwrap();
        for bad in [
            "--upload-pack=touch /tmp/x",
            "HEAD",
            "abc",
            &"g".repeat(40),
            "",
        ] {
            let results = check(&built, bad, &built.tree, &config(scratch.path()));
            assert_eq!(outcomes(&results), (REJECT, REJECT), "{bad}");
            assert_eq!(codes(&results)[0], "object_id_invalid");
        }
        let results = check(&built, &built.base, "--x", &config(scratch.path()));
        assert_eq!(codes(&results)[0], "object_id_invalid");
    }

    #[test]
    fn an_unreadable_base_repository_or_missing_base_commit_escalates() {
        let built = built();
        let scratch = tempfile::tempdir().unwrap();
        let bytes = built.artifact.bytes_for_audit().unwrap();
        let parsed = parse(bytes).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let results = run_apply(
            &parsed,
            &Base {
                source_repo: elsewhere.path(),
                base_ref: &built.base,
                result_tree: &built.tree,
            },
            &config(scratch.path()),
        );
        assert_eq!(outcomes(&results), (ESCALATE, ESCALATE));
        assert_eq!(codes(&results)[0], "base_unavailable");
        let absent = "2".repeat(40);
        let results = check(&built, &absent, &built.tree, &config(scratch.path()));
        assert_eq!(outcomes(&results), (ESCALATE, ESCALATE));
        assert_eq!(codes(&results)[0], "base_unavailable");
    }

    #[test]
    fn a_bare_source_repository_is_read_through_its_objects_directory() {
        let built = built();
        let bare = tempfile::tempdir().unwrap();
        run_git(
            bare.path(),
            &[
                "clone",
                "-q",
                "--bare",
                built.repo.path().to_str().unwrap(),
                "b",
            ],
        );
        let scratch = tempfile::tempdir().unwrap();
        let bytes = built.artifact.bytes_for_audit().unwrap();
        let parsed = parse(bytes).unwrap();
        let results = run_apply(
            &parsed,
            &Base {
                source_repo: &bare.path().join("b"),
                base_ref: &built.base,
                result_tree: &built.tree,
            },
            &config(scratch.path()),
        );
        assert_eq!(
            outcomes(&results),
            (Outcome::Pass, Outcome::Pass),
            "{results:?}"
        );
    }

    #[test]
    fn an_unusable_scratch_location_or_zero_timeout_escalates() {
        let built = built();
        let file = tempfile::NamedTempFile::new().unwrap();
        let results = check(&built, &built.base, &built.tree, &config(file.path()));
        assert_eq!(outcomes(&results), (ESCALATE, ESCALATE));
        assert_eq!(codes(&results)[0], "apply_unavailable");
        let scratch = tempfile::tempdir().unwrap();
        let mut slow = config(scratch.path());
        slow.apply_timeout = Duration::ZERO;
        let results = check(&built, &built.base, &built.tree, &slow);
        assert_eq!(outcomes(&results), (ESCALATE, ESCALATE));
        assert_eq!(codes(&results)[0], "apply_timeout");
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_source_repositorys_hooks_and_config_never_run() {
        let built = built();
        let marker = built.repo.path().join("..").join(format!(
            "marker-{}",
            built.repo.path().file_name().unwrap().to_string_lossy()
        ));
        let hook = built.repo.path().join("evil.sh");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        run_git(
            built.repo.path(),
            &[
                "config",
                "core.hooksPath",
                built.repo.path().to_str().unwrap(),
            ],
        );
        run_git(
            built.repo.path(),
            &["config", "core.fsmonitor", hook.to_str().unwrap()],
        );
        run_git(
            built.repo.path(),
            &["config", "core.sshCommand", hook.to_str().unwrap()],
        );
        run_git(
            built.repo.path(),
            &["config", "filter.x.clean", hook.to_str().unwrap()],
        );
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let results = check(&built, &built.base, &built.tree, &config(scratch.path()));
        assert_eq!(
            outcomes(&results),
            (Outcome::Pass, Outcome::Pass),
            "{results:?}"
        );
        assert!(!marker.exists());
    }

    fn wrapper(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_missing_git_binary_or_failing_late_steps_escalate_and_a_lying_listing_is_rejected() {
        let built = built();
        let scratch = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let mut config = config(scratch.path());
        config.git = tools.path().join("no-such-git");
        let results = check(&built, &built.base, &built.tree, &config);
        assert_eq!(codes(&results)[0], "apply_unavailable");
        let guarded = |name: &str, on: &str, action: &str| {
            wrapper(
                tools.path(),
                name,
                &format!("for a in \"$@\"; do if [ \"$a\" = \"{on}\" ]; then {action}; fi; done\nexec git \"$@\""),
            )
        };
        config.git = guarded("no-write-tree", "write-tree", "exit 1");
        let results = check(&built, &built.base, &built.tree, &config);
        assert_eq!(outcomes(&results), (ESCALATE, ESCALATE));
        assert_eq!(codes(&results)[0], "apply_unavailable");
        config.git = guarded("bad-raw", "diff-tree", "printf 'junk'; exit 0");
        let results = check(&built, &built.base, &built.tree, &config);
        assert_eq!(codes(&results)[0], "apply_unavailable");
        config.git = guarded(
            "lying-raw",
            "diff-tree",
            "printf ':100644 100644 a b M\\0evil/path\\0'; exit 0",
        );
        let results = check(&built, &built.base, &built.tree, &config);
        assert_eq!(outcomes(&results), (Outcome::Pass, REJECT), "{results:?}");
        assert_eq!(codes(&results), ["parser_disagreement"]);
    }

    #[test]
    fn git_runs_with_a_scrubbed_environment_and_hardened_config() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = scrubbed(
            Path::new("git"),
            dir.path(),
            dir.path(),
            Some(Path::new("/objs")),
        );
        let keys: Vec<String> = cmd
            .get_envs()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for forbidden in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_WORK_TREE",
            "GIT_EXEC_PATH",
            "SSH_AUTH_SOCK",
        ] {
            assert!(!keys.iter().any(|k| k == forbidden), "{forbidden}");
        }
        for required in [
            "GIT_CONFIG_NOSYSTEM",
            "GIT_CONFIG_GLOBAL",
            "HOME",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_TERMINAL_PROMPT",
        ] {
            assert!(keys.iter().any(|k| k == required), "{required}");
        }
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        for needed in [
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "protocol.allow=never",
        ] {
            assert!(args.iter().any(|a| a == needed), "{needed}");
        }
    }

    fn raw(path: &str, mode: &str, status: char) -> Raw {
        Raw {
            new_mode: mode.to_string(),
            status,
            path: path.to_string(),
        }
    }

    #[test]
    fn the_raw_listing_must_stay_inside_what_the_text_parser_saw() {
        let patch = added_file("src/a.rs", "100644", "x");
        let parsed = parse(patch.as_bytes()).unwrap();
        assert!(agrees(&[raw("src/a.rs", "100644", 'A')], &parsed));
        assert!(agrees(&[], &parsed));
        assert!(!agrees(&[raw("src/other.rs", "100644", 'A')], &parsed));
        assert!(!agrees(&[raw("src/a.rs", "100755", 'A')], &parsed));
        assert!(!agrees(&[raw("src/a.rs", "120000", 'M')], &parsed));
        assert!(agrees(&[raw("src/a.rs", "000000", 'D')], &parsed));
        let mode_less = "diff --git a/m b/m\nsimilarity index 100%\ncopy from m\ncopy to n\n";
        let parsed = parse(mode_less.as_bytes()).unwrap();
        assert!(agrees(&[raw("n", "100644", 'A')], &parsed));
    }

    #[test]
    fn raw_listings_parse_and_garbage_does_not() {
        let good = b":100644 100755 aaaa bbbb M\0a/b.txt\0:000000 100644 0000 cccc A\0c\0";
        let entries = parse_raw(good).unwrap();
        assert_eq!(
            entries,
            [raw("a/b.txt", "100755", 'M'), raw("c", "100644", 'A')]
        );
        assert_eq!(parse_raw(b"").unwrap(), []);
        assert!(parse_raw(b"nonsense\0x\0").is_none());
        assert!(parse_raw(b":1 2 3\0x\0").is_none());
        assert!(parse_raw(b":100644 100644 a b M\0").is_none());
        assert!(parse_raw(&[b':', 0xff, 0, b'x', 0]).is_none());
    }

    #[test]
    fn a_failed_git_command_is_reported_as_refused_and_a_missing_binary_as_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let mut failing = scrubbed(Path::new("git"), dir.path(), dir.path(), None);
        failing.arg("definitely-not-a-git-command");
        assert_eq!(
            execute(failing, None, Duration::from_secs(10)),
            Err(Failure::Refused)
        );
        let missing = Command::new("/nonexistent/binary");
        assert_eq!(
            execute(missing, None, Duration::from_secs(1)),
            Err(Failure::Unavailable)
        );
        let mut sleeper = Command::new("sleep");
        sleeper.arg("5");
        assert_eq!(
            execute(sleeper, None, Duration::from_millis(50)),
            Err(Failure::Timeout)
        );
        assert_eq!(
            execute(
                Command::new("cat"),
                Some(b"echoed"),
                Duration::from_secs(10)
            )
            .unwrap(),
            b"echoed"
        );
    }
}
