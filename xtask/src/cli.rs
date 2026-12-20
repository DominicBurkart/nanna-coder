use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::gates::{check_release, ProcessRunner, Runner};
use crate::index::SystemClock;
use crate::publish::{publish, Env, Options, PublishError};
use crate::state::{state_path, State};
use crate::version::Version;

#[derive(Parser)]
#[command(name = "xtask", about = "Developer tooling for nanna-coder")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Release {
        #[command(subcommand)]
        action: Release,
    },
}

#[derive(Subcommand)]
enum Release {
    Status {
        version: Version,
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    Gates,
    Publish(Options),
}

pub fn run<I, T>(args: I, env: &mut Env, out: &mut dyn Write) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = write!(out, "{error}");
            return error.exit_code() as u8;
        }
    };
    let Command::Release { action } = cli.command;
    match action {
        Release::Status { version, root } => status(version, &root, out),
        Release::Gates => gates(env.runner, out),
        Release::Publish(options) => published(publish(&options, env, out), out),
    }
}

fn published(result: Result<(), PublishError>, out: &mut dyn Write) -> u8 {
    match result {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(out, "aborted: {error}");
            1
        }
    }
}

fn status(version: Version, root: &Path, out: &mut dyn Write) -> u8 {
    let state = match State::load(&state_path(root, version)) {
        Ok(state) => state,
        Err(error) => {
            let _ = writeln!(out, "{error}");
            return 1;
        }
    };
    let _ = writeln!(out, "release {} ({:?})", state.version, state.kind);
    let _ = writeln!(out, "phase: {:?}", state.phase);
    let _ = writeln!(out, "candidate: {} at {}", state.rc_tag, state.rc_commit);
    match &state.approval {
        Some(approval) => {
            let _ = writeln!(out, "approved by {}", approval.user);
        }
        None => {
            let _ = writeln!(out, "not approved");
        }
    }
    for (name, done) in &state.crates {
        let mark = if *done { "published" } else { "pending" };
        let _ = writeln!(out, "crate {name}: {mark}");
    }
    let _ = writeln!(out, "next: {}", state.phase.hint());
    0
}

fn gates(runner: &dyn Runner, out: &mut dyn Write) -> u8 {
    if check_release(runner, Path::new("."), out) {
        0
    } else {
        1
    }
}

pub fn entry<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut input = std::io::stdin().lock();
    let mut env = Env::new(&ProcessRunner, &SystemClock, &mut input);
    ExitCode::from(run(args, &mut env, &mut std::io::stdout()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gates::Outcome;
    use crate::state::{Approval, Phase};
    use crate::version::ReleaseKind;

    struct Scripted(bool);

    impl Runner for Scripted {
        fn run(&self, _dir: &Path, program: &str, _args: &[String]) -> Outcome {
            Outcome {
                success: self.0,
                stdout: String::new(),
                output: format!("{program} said so\n"),
            }
        }
    }

    fn run_text(args: &[&str], runner: &dyn Runner) -> (u8, String) {
        let mut out = Vec::new();
        let mut input: &[u8] = b"";
        let mut env = Env {
            runner,
            clock: &SystemClock,
            input: &mut input,
        };
        let code = run(args, &mut env, &mut out);
        (code, String::from_utf8(out).unwrap())
    }

    fn saved_state(root: &std::path::Path) -> State {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let mut state = State::start(
            Version::new(0, 1, 0),
            ReleaseKind::Minor,
            commit,
            &["nanna", "nanna-effects"],
        )
        .unwrap();
        state.advance(Phase::Benched).unwrap();
        state.advance(Phase::Reported).unwrap();
        state
            .approve(Approval {
                user: "dominic".to_string(),
                release_md_sha256: "a".repeat(64),
                rc_commit: commit.to_string(),
            })
            .unwrap();
        state.advance(Phase::Publishing).unwrap();
        state.mark_published("nanna-effects").unwrap();
        state
            .save(&state_path(root, Version::new(0, 1, 0)))
            .unwrap();
        state
    }

    #[test]
    fn status_prints_the_phase_candidate_approval_crates_and_next_step() {
        let dir = tempfile::tempdir().unwrap();
        saved_state(dir.path());
        let root = dir.path().to_str().unwrap();
        let (code, text) = run_text(
            &["xtask", "release", "status", "0.1.0", "--root", root],
            &Scripted(true),
        );
        assert_eq!(code, 0);
        assert!(text.contains("release 0.1.0 (Minor)"));
        assert!(text.contains("phase: Publishing"));
        assert!(text.contains("v0.1.0-rc.1 at 0123456789abcdef0123456789abcdef01234567"));
        assert!(text.contains("approved by dominic"));
        assert!(text.contains("crate nanna: pending"));
        assert!(text.contains("crate nanna-effects: published"));
        assert!(text.contains("next: finish publishing the remaining crates"));
    }

    #[test]
    fn status_says_when_nothing_is_approved() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = saved_state(dir.path());
        state.approval = None;
        state
            .save(&state_path(dir.path(), Version::new(0, 1, 0)))
            .unwrap();
        let root = dir.path().to_str().unwrap();
        let (_, text) = run_text(
            &["xtask", "release", "status", "0.1.0", "--root", root],
            &Scripted(true),
        );
        assert!(text.contains("not approved"));
    }

    #[test]
    fn status_of_an_unknown_release_fails_and_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let (code, text) = run_text(
            &["xtask", "release", "status", "9.9.9", "--root", root],
            &Scripted(true),
        );
        assert_eq!(code, 1);
        let expected = state_path(dir.path(), Version::new(9, 9, 9));
        assert!(text.contains(&expected.display().to_string()));
    }

    #[test]
    fn gates_pass_only_when_every_gate_passes() {
        let (code, text) = run_text(&["xtask", "release", "gates"], &Scripted(true));
        assert_eq!(code, 0);
        for name in ["deny", "audit", "publish-contract", "package"] {
            assert!(text.contains(&format!("pass {name}")), "{name}");
        }
        assert!(!text.contains("FAIL"));
    }

    #[test]
    fn a_failing_gate_prints_its_output_and_fails_the_command() {
        let (code, text) = run_text(&["xtask", "release", "gates"], &Scripted(false));
        assert_eq!(code, 1);
        assert!(text.contains("FAIL deny\ncargo said so\n"));
        assert!(text.contains("FAIL package"));
    }

    #[test]
    fn a_bad_version_or_command_is_a_usage_error_and_help_succeeds() {
        let (code, text) = run_text(&["xtask", "release", "status", "1.2"], &Scripted(true));
        assert_eq!(code, 2);
        assert!(text.contains("MAJOR.MINOR.PATCH"));
        let (code, _) = run_text(&["xtask"], &Scripted(true));
        assert_eq!(code, 2);
        let (code, text) = run_text(&["xtask", "--help"], &Scripted(true));
        assert_eq!(code, 0);
        assert!(text.contains("release"));
    }

    #[test]
    fn publish_parses_its_flags_and_reports_why_it_aborted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let flags = ["--root", root, "--checkout", root, "--dry-run"];
        let mut args = vec!["xtask", "release", "publish", "0.1.0"];
        args.extend(flags);
        let (code, text) = run_text(&args, &Scripted(true));
        assert_eq!(code, 1);
        assert!(text.starts_with("aborted: cannot read or write"), "{text}");
    }

    #[test]
    fn publishing_an_already_published_release_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = saved_state(dir.path());
        state.phase = Phase::Published;
        let path = state_path(dir.path(), Version::new(0, 1, 0));
        state.save(&path).unwrap();
        let root = dir.path().to_str().unwrap();
        let args = ["xtask", "release", "publish", "0.1.0", "--root", root];
        let (code, text) = run_text(&args, &Scripted(true));
        assert_eq!(code, 0);
        assert!(text.contains("already published"));
    }
}
