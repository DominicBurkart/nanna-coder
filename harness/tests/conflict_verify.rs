#[path = "support/conflict_repo.rs"]
mod conflict_repo;

use conflict_repo::Repo;
use nanna::conflict::{
    cli, verify, ConflictKind, Level, Merge, MergeState, Operation, Origin, ResultSource, Status,
    Take, Verdict,
};

const BASE: &str = "fn keep() {}\n\nfn tail() {}\n";
const OURS: &str = "fn keep() {}\n\nfn ours() {}\n\nfn tail() {}\n";
const THEIRS: &str = "fn keep() {}\n\nfn theirs() {}\n\nfn tail() {}\n";
const GOOD: &str = "fn keep() {}\n\nfn ours() {}\n\nfn theirs() {}\n\nfn tail() {}\n";

fn conflicted() -> Repo {
    let repo = Repo::new();
    repo.diverge(
        &[
            ("lib.rs", BASE),
            ("other.txt", "same\n"),
            ("clean.txt", "a\n"),
        ],
        &[("lib.rs", Some(OURS))],
        &[("lib.rs", Some(THEIRS)), ("clean.txt", Some("b\n"))],
    );
    repo.merge_conflicting();
    repo
}

fn run(repo: &Repo, result: ResultSource) -> Verdict {
    let state = MergeState::detect(repo.path()).unwrap();
    verify(repo.path(), &state, &result, Origin::Resolver).unwrap()
}

fn resolved(content: &str) -> Verdict {
    let repo = conflicted();
    repo.write("lib.rs", content);
    repo.git(&["add", "lib.rs"]);
    run(&repo, ResultSource::WorkTree)
}

fn status(verdict: &Verdict, level: Level) -> Status {
    verdict.level(level).status
}

fn statuses(verdict: &Verdict) -> [Status; 5] {
    [
        Level::Unresolved,
        Level::Parse,
        Level::Preservation,
        Level::Scope,
        Level::Oracles,
    ]
    .map(|level| status(verdict, level))
}

use Status::{Fail, NotRun, Pass};

#[test]
fn detection_pins_the_commits_and_loading_matches_git() {
    let repo = conflicted();
    let state = MergeState::detect(repo.path()).unwrap();
    assert_eq!(state.operation, Operation::Merge);
    assert_eq!(state.ours, repo.git(&["rev-parse", "HEAD"]));
    assert_eq!(state.theirs, repo.git(&["rev-parse", "other"]));
    let merge = Merge::load(repo.path(), &state).unwrap();
    assert_eq!(merge.files.len(), 1);
    let file = &merge.files[0];
    assert_eq!(
        (file.path.as_str(), file.kind),
        ("lib.rs", ConflictKind::Content)
    );
    assert_eq!(file.ours.as_ref().unwrap().text.as_deref(), Some(OURS));
    let marked = file.marked.as_ref().unwrap();
    assert_eq!(marked.hunks().count(), 1);
    assert!(marked.hunks().all(|h| h.base.is_some()));
    assert_eq!(file.hunk_ids().len(), 1);
    let again = Merge::load(repo.path(), &state).unwrap();
    assert_eq!(again.files[0].hunk_ids(), file.hunk_ids());
}

#[test]
fn an_untouched_conflict_fails_level_one() {
    let repo = conflicted();
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Unresolved), Fail);
    assert_eq!(verdict.level(Level::Unresolved).hunks.len(), 1);
}

#[test]
fn markers_staged_as_a_resolution_fail_level_one() {
    let repo = conflicted();
    repo.git(&["add", "lib.rs"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Unresolved), Fail);
}

#[test]
fn a_good_staged_resolution_passes_four_levels_and_claims_no_more() {
    let repo = conflicted();
    repo.write("lib.rs", GOOD);
    repo.git(&["add", "lib.rs"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(
        statuses(&verdict),
        [Pass, Pass, Pass, Pass, NotRun],
        "{verdict:#?}"
    );
    assert_eq!(verdict.highest_level_run, Some(4));
    assert!(!verdict.blocked);
    assert_eq!(verdict.flags, 0);
    assert_eq!(
        verdict.summary,
        "no problem found at levels 1-4; 0 flags; not run: 5; highest level run: 4"
    );
    let json = serde_json::to_value(&verdict).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["highest_level_run"], 4);
    assert_eq!(json["levels"][4]["status"], "not_run");
    assert_eq!(json["levels"][4]["level"], "oracles");
    assert_eq!(json["origin"], "resolver");
    let blocking: Vec<_> = (0..5)
        .map(|n| json["levels"][n]["blocking"].clone())
        .collect();
    assert_eq!(blocking, [true, true, false, true, false]);
    let back: Verdict = serde_json::from_value(json).unwrap();
    assert_eq!(back, verdict);
}

#[test]
fn an_unstaged_resolution_or_a_later_edit_is_unresolved() {
    let repo = conflicted();
    repo.write("lib.rs", GOOD);
    assert_eq!(
        status(&run(&repo, ResultSource::WorkTree), Level::Unresolved),
        Fail
    );
    repo.git(&["add", "lib.rs"]);
    repo.write("lib.rs", &format!("{GOOD}fn late() {{}}\n"));
    assert_eq!(
        status(&run(&repo, ResultSource::WorkTree), Level::Unresolved),
        Fail
    );
}

const MINE: &str = "fn keep() {}\n\nfn mine() {}\n\nfn tail() {}\n";

#[test]
fn an_explicit_take_of_either_side_is_not_a_drop() {
    for (content, take) in [(OURS, Take::Ours), (THEIRS, Take::Theirs)] {
        let verdict = resolved(content);
        assert_eq!(
            statuses(&verdict),
            [Pass, Pass, Pass, Pass, NotRun],
            "{verdict:#?}"
        );
        let changes = &verdict.level(Level::Preservation).changes;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].id, verdict.conflicts[0].hunks[0]);
        assert_eq!(changes[0].taken, Some(take));
        assert!(changes[0].dropped.is_empty() && changes[0].added.is_empty());
    }
}

#[test]
fn an_edit_that_drops_lines_is_an_advisory_flag_listed_per_hunk() {
    let verdict = resolved(MINE);
    assert_eq!(
        statuses(&verdict),
        [Pass, Pass, Fail, Pass, NotRun],
        "{verdict:#?}"
    );
    let report = verdict.level(Level::Preservation);
    assert!(!report.blocking);
    assert!(!verdict.blocked);
    assert_eq!(report.hunks, verdict.conflicts[0].hunks);
    let change = &report.changes[0];
    assert_eq!(change.taken, None);
    assert_eq!(change.dropped, ["fn ours() {}", "fn theirs() {}"]);
    assert_eq!(change.added, ["fn mine() {}"]);
    assert_eq!(verdict.flags, report.findings.len());
    assert_eq!(
        verdict.summary,
        format!(
            "no problem found at levels 1-2, 4; {} flags; not run: 5; highest level run: 4",
            verdict.flags
        )
    );
}

fn two_regions() -> Repo {
    let repo = Repo::new();
    let file = |top: &str, last: &str| format!("{top}\nb\nc\nd\ne\nf\ng\nh\n{last}\nj\n");
    repo.diverge(
        &[("notes", &file("a", "i"))],
        &[("notes", Some(&file("a", "ours")))],
        &[("notes", Some(&file("clean", "theirs")))],
    );
    repo.merge_conflicting();
    repo
}

#[test]
fn taking_a_whole_file_still_flags_a_cleanly_merged_change_it_loses() {
    let repo = two_regions();
    repo.git(&["checkout", "-q", "--ours", "notes"]);
    repo.git(&["add", "notes"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    let report = verdict.level(Level::Preservation);
    assert_eq!(report.status, Fail, "{verdict:#?}");
    assert!(report.findings.iter().any(|f| f.reason.contains("clean")));
    assert!(!report
        .findings
        .iter()
        .any(|f| f.reason.ends_with(": theirs")));
    assert_eq!(report.changes[0].taken, Some(Take::Ours));
}

#[test]
fn an_edit_elsewhere_in_the_file_does_not_hide_a_take() {
    let repo = two_regions();
    repo.write("notes", "clean\nadded\nb\nc\nd\ne\nf\ng\nh\ntheirs\nj\n");
    repo.git(&["add", "notes"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    let report = verdict.level(Level::Preservation);
    assert_eq!(report.status, Pass, "{verdict:#?}");
    assert_eq!(report.changes[0].taken, Some(Take::Theirs));
}

#[test]
fn a_syntax_error_fails_level_two() {
    let repo = conflicted();
    repo.write("lib.rs", &GOOD.replace("fn theirs() {}", "fn theirs() {"));
    repo.git(&["add", "lib.rs"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Parse), Fail);
    assert!(verdict.blocked);
    assert!(
        verdict.summary.starts_with("blocked at level 2;"),
        "{}",
        verdict.summary
    );
}

#[test]
fn changes_outside_the_conflict_fail_scope() {
    type Edit = fn(&Repo);
    let edits: &[(&str, Edit)] = &[
        ("staged edit", |r| {
            r.write("other.txt", "changed\n");
            r.git(&["add", "other.txt"]);
        }),
        ("unstaged edit", |r| r.write("other.txt", "changed\n")),
        ("untracked file", |r| r.write("new.txt", "n\n")),
        ("staged deletion", |r| {
            r.git(&["rm", "-q", "other.txt"]);
        }),
        ("unstaged deletion", |r| {
            std::fs::remove_file(r.path().join("other.txt")).unwrap()
        }),
        ("reverted clean merge", |r| {
            r.write("clean.txt", "a\n");
            r.git(&["add", "clean.txt"]);
        }),
    ];
    for (why, edit) in edits {
        let repo = conflicted();
        repo.write("lib.rs", GOOD);
        repo.git(&["add", "lib.rs"]);
        edit(&repo);
        let verdict = run(&repo, ResultSource::WorkTree);
        assert_eq!(
            statuses(&verdict),
            [Pass, Pass, Pass, Fail, NotRun],
            "{why}"
        );
        assert!(!verdict.level(Level::Scope).findings.is_empty(), "{why}");
        assert!(verdict.blocked, "{why}");
        let state = MergeState::detect(repo.path()).unwrap();
        let external = verify(
            repo.path(),
            &state,
            &ResultSource::WorkTree,
            Origin::External,
        )
        .unwrap();
        assert_eq!(status(&external, Level::Scope), Fail, "{why}");
        assert!(!external.level(Level::Scope).blocking, "{why}");
        assert!(!external.blocked, "{why}");
        assert!(external.flags > 0, "{why}");
    }
}

#[test]
fn a_committed_resolution_is_verified_from_explicit_commits() {
    let repo = conflicted();
    repo.write("lib.rs", GOOD);
    let result = repo.commit("resolved");
    let state = MergeState::from_revs(repo.path(), Operation::Merge, "HEAD^1", "HEAD^2").unwrap();
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::Commit(result),
        Origin::Resolver,
    )
    .unwrap();
    assert_eq!(
        statuses(&verdict),
        [Pass, Pass, Pass, Pass, NotRun],
        "{verdict:#?}"
    );
    repo.write("other.txt", "sneaky\n");
    let amended = repo.commit("extra");
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::Commit(amended),
        Origin::Resolver,
    )
    .unwrap();
    assert_eq!(status(&verdict, Level::Scope), Fail);
}

#[test]
fn cherry_pick_and_rebase_use_the_picked_parent_as_base() {
    for (operation, args) in [
        (Operation::CherryPick, ["cherry-pick", "other"]),
        (Operation::Rebase, ["rebase", "other"]),
    ] {
        let repo = Repo::new();
        repo.diverge(
            &[("lib.rs", BASE)],
            &[("lib.rs", Some(OURS))],
            &[("lib.rs", Some(THEIRS))],
        );
        assert!(!repo.try_git(&args).status.success());
        let state = MergeState::detect(repo.path()).unwrap();
        assert_eq!(state.operation, operation);
        assert!(state.base.is_some());
        repo.write("lib.rs", GOOD);
        repo.git(&["add", "lib.rs"]);
        let verdict = verify(
            repo.path(),
            &state,
            &ResultSource::WorkTree,
            Origin::Resolver,
        )
        .unwrap();
        assert_eq!(
            statuses(&verdict),
            [Pass, Pass, Pass, Pass, NotRun],
            "{verdict:#?}"
        );
    }
}

#[test]
fn a_repository_with_no_merge_in_progress_is_an_error() {
    let repo = Repo::new();
    repo.write("a", "a\n");
    repo.commit("a");
    assert!(MergeState::detect(repo.path()).is_err());
}

#[test]
fn a_text_conflict_leaves_the_parse_level_not_run() {
    let repo = Repo::new();
    repo.diverge(
        &[("notes", "a\nb\nc\n")],
        &[("notes", Some("a\nours\nc\n"))],
        &[("notes", Some("a\ntheirs\nc\n"))],
    );
    repo.merge_conflicting();
    repo.write("notes", "a\nours\ntheirs\nc\n");
    repo.git(&["add", "notes"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Parse), NotRun);
    assert_eq!(verdict.level(Level::Parse).hunks.len(), 1);
    assert!(verdict.level(Level::Parse).reason.is_some());
    assert!(!verdict.blocked);
    assert_eq!(
        verdict.summary,
        "no problem found at levels 1, 3-4; 0 flags; not run: 2, 5; highest level run: 4"
    );
}

#[test]
fn taking_a_side_of_a_modify_delete_or_binary_conflict_is_not_a_drop() {
    let repo = Repo::new();
    repo.diverge(
        &[("gone.rs", BASE), ("blob.bin", "a\0b")],
        &[("gone.rs", None), ("blob.bin", Some("a\0ours"))],
        &[("gone.rs", Some(THEIRS)), ("blob.bin", Some("a\0theirs"))],
    );
    repo.merge_conflicting();
    let state = MergeState::detect(repo.path()).unwrap();
    let merge = Merge::load(repo.path(), &state).unwrap();
    let kinds: Vec<_> = merge
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("blob.bin", ConflictKind::Binary),
            ("gone.rs", ConflictKind::ModifyDelete)
        ]
    );
    assert!(merge.files.iter().all(|f| f.hunk_ids().len() == 1));
    repo.git(&["rm", "-q", "gone.rs"]);
    repo.git(&["checkout", "-q", "--ours", "blob.bin"]);
    repo.git(&["add", "blob.bin"]);
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::WorkTree,
        Origin::Resolver,
    )
    .unwrap();
    assert_eq!(status(&verdict, Level::Unresolved), Pass, "{verdict:#?}");
    assert_eq!(status(&verdict, Level::Preservation), Pass);
    let taken: Vec<_> = verdict
        .level(Level::Preservation)
        .changes
        .iter()
        .map(|change| (change.path.as_str(), change.taken))
        .collect();
    assert_eq!(
        taken,
        [
            ("blob.bin", Some(Take::Ours)),
            ("gone.rs", Some(Take::Ours))
        ]
    );
    assert_eq!(status(&verdict, Level::Scope), Pass);
    repo.write("blob.bin", "a\0neither");
    repo.git(&["add", "blob.bin"]);
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::WorkTree,
        Origin::Resolver,
    )
    .unwrap();
    assert_eq!(status(&verdict, Level::Preservation), Fail);
}

#[test]
fn rename_conflicts_are_reported_as_unchecked_rather_than_passed() {
    let repo = Repo::new();
    repo.diverge(
        &[("a.txt", "one\ntwo\nthree\nfour\nfive\n")],
        &[
            ("a.txt", None),
            ("b.txt", Some("one\ntwo\nthree\nfour\nfive\n")),
        ],
        &[
            ("a.txt", None),
            ("c.txt", Some("one\ntwo\nthree\nfour\nfive\n")),
        ],
    );
    repo.merge_conflicting();
    let state = MergeState::detect(repo.path()).unwrap();
    repo.git(&["rm", "-q", "--cached", "a.txt"]);
    repo.git(&["add", "b.txt"]);
    repo.git(&["rm", "-q", "-f", "c.txt"]);
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::WorkTree,
        Origin::Resolver,
    )
    .unwrap();
    assert_ne!(status(&verdict, Level::Preservation), Pass, "{verdict:#?}");
    assert_eq!(status(&verdict, Level::Scope), Pass, "{verdict:#?}");
}

#[test]
fn findings_and_reasons_are_bounded() {
    let repo = Repo::new();
    repo.write("seed", "s\n");
    repo.commit("seed");
    let long = "x".repeat(2_000);
    let base: Vec<(String, String)> = (0..40).map(|n| (format!("f{n}"), "b\n".into())).collect();
    for (path, text) in &base {
        repo.write(path, text);
    }
    repo.commit("base");
    repo.git(&["checkout", "-q", "-b", "other"]);
    for (path, _) in &base {
        repo.write(path, &format!("{long}\n"));
    }
    repo.commit("theirs");
    repo.git(&["checkout", "-q", "main"]);
    for (path, _) in &base {
        repo.write(path, "ours\n");
    }
    repo.commit("ours");
    repo.merge_conflicting();
    for (path, _) in &base {
        repo.write(path, "neither\n");
    }
    repo.git(&["add", "-A"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    let report = verdict.level(Level::Preservation);
    assert!(report.findings.len() <= 20);
    assert!(report.omitted_findings >= 20);
    assert_eq!(report.hunks.len(), 40);
    assert_eq!(report.changes.len(), 40);
    assert!(report
        .changes
        .iter()
        .flat_map(|change| &change.dropped)
        .all(|line| line.chars().count() <= 200));
    assert_eq!(
        verdict.flags,
        report.findings.len() + report.omitted_findings
    );
    assert!(report
        .findings
        .iter()
        .all(|f| f.reason.chars().count() <= 200));
}

#[test]
fn verification_runs_nothing_from_the_repository_and_writes_nothing() {
    let repo = conflicted();
    let sentinel = repo.outside().join("ran");
    let script = repo.outside().join("sentinel.sh");
    let shell = which::which("sh").unwrap();
    std::fs::write(
        &script,
        format!("#!{}\n: > '{}'\n", shell.display(), sentinel.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo.write("lib.rs", GOOD);
    repo.git(&["add", "lib.rs"]);
    let command = script.to_str().unwrap();
    for key in [
        "core.fsmonitor",
        "filter.x.clean",
        "filter.x.smudge",
        "filter.x.process",
        "diff.x.textconv",
        "diff.external",
        "merge.x.driver",
    ] {
        repo.git(&["config", key, command]);
    }
    repo.write(".git/info/attributes", "* filter=x diff=x merge=x\n");
    for hook in ["post-index-change", "reference-transaction", "pre-commit"] {
        std::fs::copy(&script, repo.path().join(".git/hooks").join(hook)).unwrap();
    }
    repo.write("clean.txt", "b\n");
    let count = || walk(&repo.path().join(".git/objects"));
    let (objects, index) = (
        count(),
        std::fs::read(repo.path().join(".git/index")).unwrap(),
    );
    let _ = run(&repo, ResultSource::WorkTree);
    assert!(!sentinel.exists());
    assert_eq!(count(), objects);
    assert_eq!(
        std::fs::read(repo.path().join(".git/index")).unwrap(),
        index
    );
}

fn walk(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path)
            } else {
                1
            }
        })
        .sum()
}

#[cfg(feature = "eval-runner")]
#[test]
fn the_cli_prints_the_verdict_and_signals_failure_in_its_exit_code() {
    let repo = conflicted();
    let cli = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_conflict-verify"))
            .arg("--repo")
            .arg(repo.path())
            .args(args)
            .output()
            .unwrap()
    };
    let failed = cli(&[]);
    assert_eq!(failed.status.code(), Some(1));
    let verdict: Verdict = serde_json::from_slice(&failed.stdout).unwrap();
    assert!(verdict.blocked);
    repo.write("lib.rs", GOOD);
    repo.git(&["add", "lib.rs"]);
    assert_eq!(cli(&[]).status.code(), Some(0));
    repo.write("new.txt", "n\n");
    assert_eq!(cli(&[]).status.code(), Some(1));
    assert_eq!(cli(&["--origin", "external"]).status.code(), Some(0));
    std::fs::remove_file(repo.path().join("new.txt")).unwrap();
    repo.commit("resolved");
    let explicit = cli(&["--ours", "HEAD^1", "--theirs", "HEAD^2", "--result", "HEAD"]);
    assert_eq!(explicit.status.code(), Some(0), "{explicit:?}");
    let error = cli(&[]);
    assert_eq!(error.status.code(), Some(2));
    assert!(error.stdout.is_empty());
}

#[test]
fn a_resolution_that_changes_the_file_mode_fails_preservation() {
    let repo = conflicted();
    repo.write("lib.rs", GOOD);
    repo.git(&["add", "lib.rs"]);
    repo.git(&["update-index", "--chmod=+x", "lib.rs"]);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        repo.path().join("lib.rs"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Preservation), Fail, "{verdict:#?}");
}

#[test]
fn a_file_added_on_both_sides_has_hunks_and_a_verdict() {
    let repo = Repo::new();
    repo.diverge(
        &[("seed", "s\n")],
        &[("new.py", Some("def a():\n    pass\n"))],
        &[("new.py", Some("def b():\n    pass\n"))],
    );
    repo.merge_conflicting();
    let state = MergeState::detect(repo.path()).unwrap();
    let merge = Merge::load(repo.path(), &state).unwrap();
    assert_eq!(merge.files[0].kind, ConflictKind::AddAdd);
    assert!(merge.files[0].marked.is_some());
    repo.write("new.py", "def a():\n    pass\n\n\ndef b():\n    pass\n");
    repo.git(&["add", "new.py"]);
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::WorkTree,
        Origin::Resolver,
    )
    .unwrap();
    assert_eq!(
        statuses(&verdict),
        [Pass, Pass, Pass, Pass, NotRun],
        "{verdict:#?}"
    );
}

#[test]
fn content_that_looks_like_markers_is_not_confused_with_them() {
    let text = |middle: &str| format!("Title\n=======\n<<<<<<< sample\n{middle}\n>>>>>>> sample\n");
    let repo = Repo::new();
    repo.diverge(
        &[("doc.md", &text("base"))],
        &[("doc.md", Some(&text("ours")))],
        &[("doc.md", Some(&text("theirs")))],
    );
    repo.merge_conflicting();
    let state = MergeState::detect(repo.path()).unwrap();
    let merge = Merge::load(repo.path(), &state).unwrap();
    let file = &merge.files[0];
    assert!(file.marker_size > 7);
    assert_eq!(file.marked.as_ref().unwrap().hunks().count(), 1);
    repo.write("doc.md", &text("ours\ntheirs"));
    repo.git(&["add", "doc.md"]);
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::WorkTree,
        Origin::Resolver,
    )
    .unwrap();
    assert_eq!(status(&verdict, Level::Unresolved), Pass, "{verdict:#?}");
}

#[test]
fn a_result_removed_from_a_modify_delete_conflict_is_not_reported_as_parsed() {
    let repo = Repo::new();
    repo.diverge(
        &[("gone.rs", BASE)],
        &[("gone.rs", None)],
        &[("gone.rs", Some(THEIRS))],
    );
    repo.merge_conflicting();
    repo.git(&["rm", "-q", "gone.rs"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Parse), Status::NotRun);
    assert!(!verdict.summary.contains("no problem found at levels 1-4"));
}

#[test]
fn a_symlink_result_does_not_pass_the_marker_check() {
    let repo = conflicted();
    repo.git(&["rm", "-q", "--cached", "lib.rs"]);
    std::fs::remove_file(repo.path().join("lib.rs")).unwrap();
    std::os::unix::fs::symlink("<<<<<<< x", repo.path().join("lib.rs")).unwrap();
    repo.git(&["add", "lib.rs"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_ne!(status(&verdict, Level::Unresolved), Status::Pass);
    assert!(verdict.blocked);
}

#[test]
fn an_oversized_result_with_markers_does_not_pass_the_marker_check() {
    let mut big = String::from(
        "fn keep() {}\n<<<<<<< HEAD\nfn ours() {}\n=======\nfn theirs() {}\n>>>>>>> other\n",
    );
    big.push_str(&"// pad pad pad pad pad pad pad pad\n".repeat(400_000));
    let verdict = resolved(&big);
    assert_ne!(status(&verdict, Level::Unresolved), Status::Pass);
    assert!(verdict.blocked);
}

#[test]
fn literal_default_size_markers_are_caught_when_the_conflict_uses_a_longer_marker() {
    let repo = Repo::new();
    let base = "title\n=======\nx\n";
    repo.diverge(
        &[("notes.txt", base)],
        &[("notes.txt", Some("title\n=======\ny\n"))],
        &[("notes.txt", Some("title\n=======\nz\n"))],
    );
    repo.merge_conflicting();
    let state = MergeState::detect(repo.path()).unwrap();
    let merge = Merge::load(repo.path(), &state).unwrap();
    assert!(merge.files[0].marker_size > 7);
    repo.write(
        "notes.txt",
        "title\n=======\n<<<<<<< HEAD\ny\n=======\nz\n>>>>>>> other\n",
    );
    repo.git(&["add", "notes.txt"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Unresolved), Fail, "{verdict:#?}");
    assert!(verdict.blocked);
}

#[test]
fn an_unreadable_result_for_a_non_text_conflict_leaves_level_one_not_run() {
    let repo = Repo::new();
    repo.diverge(
        &[("blob.bin", "a\0b")],
        &[("blob.bin", Some("a\0ours"))],
        &[("blob.bin", Some("a\0theirs"))],
    );
    repo.merge_conflicting();
    repo.git(&["rm", "-q", "--cached", "blob.bin"]);
    std::fs::remove_file(repo.path().join("blob.bin")).unwrap();
    std::os::unix::fs::symlink("target", repo.path().join("blob.bin")).unwrap();
    repo.git(&["add", "blob.bin"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Unresolved), NotRun, "{verdict:#?}");
}

#[test]
fn parse_and_marker_failures_are_blocking_levels() {
    let repo = conflicted();
    repo.write("lib.rs", &GOOD.replace("fn theirs() {}", "fn theirs() {"));
    repo.git(&["add", "lib.rs"]);
    let verdict = run(&repo, ResultSource::WorkTree);
    assert_eq!(status(&verdict, Level::Parse), Fail);
    assert!(verdict.level(Level::Parse).blocking);
    assert!(verdict.level(Level::Unresolved).blocking);
    assert!(verdict.blocked);
}

fn in_process(repo: &Repo, args: &[&str]) -> (u8, String, String) {
    let mut argv = vec![
        "conflict-verify".to_string(),
        "--repo".to_string(),
        repo.path().display().to_string(),
    ];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let status = cli::run(argv, &mut out, &mut err);
    (
        status,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn the_command_line_maps_the_verdict_to_its_exit_status() {
    let repo = conflicted();
    let (status, out, err) = in_process(&repo, &[]);
    assert_eq!((status, err.as_str()), (1, ""));
    assert!(serde_json::from_str::<Verdict>(&out).unwrap().blocked);
    repo.write("lib.rs", GOOD);
    repo.git(&["add", "lib.rs"]);
    assert_eq!(in_process(&repo, &[]).0, 0);
    repo.write("new.txt", "n\n");
    assert_eq!(in_process(&repo, &[]).0, 1);
    assert_eq!(in_process(&repo, &["--origin", "external"]).0, 0);
    assert_eq!(in_process(&repo, &["--origin", "resolver"]).0, 1);
    std::fs::remove_file(repo.path().join("new.txt")).unwrap();
    repo.commit("resolved");
    for operation in ["merge", "cherry-pick", "rebase"] {
        let args = [
            "--ours",
            "HEAD^1",
            "--theirs",
            "HEAD^2",
            "--result",
            "HEAD",
            "--operation",
            operation,
        ];
        let (status, out, _) = in_process(&repo, &args);
        let verdict: Verdict = serde_json::from_str(&out).unwrap();
        assert_eq!(status, u8::from(verdict.blocked), "{operation}: {out}");
    }
    let (status, out, err) = in_process(&repo, &[]);
    assert_eq!((status, out.as_str()), (2, ""));
    assert!(err.starts_with("conflict-verify: "), "{err}");
}

#[test]
fn the_command_line_reports_usage_help_and_write_failures() {
    let repo = conflicted();
    let (status, out, err) = in_process(&repo, &["--ours", "HEAD"]);
    assert_eq!((status, out.as_str()), (2, ""));
    assert!(err.contains("--theirs"), "{err}");
    let (status, out, err) = in_process(&repo, &["--help"]);
    assert_eq!((status, err.as_str()), (0, ""));
    assert!(out.contains("Exit status"), "{out}");
    let mut err = Vec::new();
    let mut full: &mut [u8] = &mut [];
    let argv = [
        std::ffi::OsString::from("conflict-verify"),
        "--repo".into(),
        repo.path().into(),
    ];
    assert_eq!(cli::run(argv, &mut full, &mut err), 2);
    assert!(String::from_utf8(err)
        .unwrap()
        .starts_with("conflict-verify: "));
}
