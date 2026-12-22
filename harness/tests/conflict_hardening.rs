#[path = "support/conflict_repo.rs"]
mod conflict_repo;

use conflict_repo::Repo;
use nanna::conflict::{
    pre_resolve, verify, ConflictKind, Level, MarkedFile, Merge, MergeState, Operation, Origin,
    ResultSource, Status, Take, Verdict,
};
use std::time::{Duration, Instant};

const BASE: &str = "fn a() {}\nfn b() {}\nfn keep() {}\n\nfn tail() {}\nfn c() {}\nfn d() {}\n";
const OURS: &str =
    "fn a() {}\nfn b() {}\nfn keep() {}\n\nfn ours() {}\n\nfn tail() {}\nfn c() {}\nfn d() {}\n";
const THEIRS: &str =
    "fn a() {}\nfn b() {}\nfn keep() {}\n\nfn theirs() {}\n\nfn tail() {}\nfn c() {}\nfn d() {}\n";
const GOOD: &str = "fn a() {}\nfn b() {}\nfn keep() {}\n\nfn ours() {}\n\nfn theirs() {}\n\n\
    fn tail() {}\nfn c() {}\nfn d() {}\n";
const LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";

fn conflicted_with(extra: &[(&str, &str)]) -> Repo {
    let repo = Repo::new();
    let mut base = vec![("lib.rs", BASE), ("clean.txt", "a\n")];
    base.extend_from_slice(extra);
    repo.diverge(
        &base,
        &[("lib.rs", Some(OURS))],
        &[("lib.rs", Some(THEIRS))],
    );
    repo.merge_conflicting();
    repo
}

fn conflicted() -> Repo {
    conflicted_with(&[])
}

fn state(repo: &Repo) -> MergeState {
    MergeState::from_revs(repo.path(), Operation::Merge, "main", "other").unwrap()
}

fn check(repo: &Repo, result: ResultSource, origin: Origin) -> Verdict {
    verify(repo.path(), &state(repo), &result, origin).unwrap()
}

fn worktree(repo: &Repo) -> Verdict {
    check(repo, ResultSource::WorkTree, Origin::Resolver)
}

fn resolve(repo: &Repo, path: &str, content: &str) -> Verdict {
    repo.write(path, content);
    repo.git(&["add", path]);
    worktree(repo)
}

#[test]
fn markers_longer_than_the_computed_size_are_leftovers() {
    let repo = conflicted_with(&[(".gitattributes", "lib.rs conflict-marker-size=10\n")]);
    repo.git(&["add", "lib.rs"]);
    let verdict = worktree(&repo);
    assert_eq!(verdict.level(Level::Unresolved).status, Status::Fail);

    let repo = conflicted();
    repo.write("clean.txt", "<<<<<<<<<<<< stray\n");
    repo.git(&["add", "clean.txt"]);
    let verdict = resolve(&repo, "lib.rs", GOOD);
    assert_eq!(verdict.level(Level::Unresolved).status, Status::Fail);
}

#[test]
fn code_added_or_changed_outside_every_hunk_blocks_the_resolver() {
    let clean = resolve(&conflicted(), "lib.rs", GOOD);
    assert_eq!(clean.level(Level::Scope).status, Status::Pass, "{clean:#?}");
    let inserted = GOOD.replace("fn b() {}\n", "fn b() {}\nfn sneaky() {}\n");
    let prepended = format!("fn sneaky() {{}}\n{GOOD}");
    let appended = format!("{GOOD}fn sneaky() {{}}\n");
    let removed = GOOD.replace("fn d() {}\n", "");
    for content in [inserted, prepended, appended, removed] {
        let repo = conflicted();
        let verdict = resolve(&repo, "lib.rs", &content);
        let scope = verdict.level(Level::Scope);
        assert_eq!(scope.status, Status::Fail, "{content}");
        assert_eq!(scope.findings[0].path, "lib.rs");
        assert!(verdict.blocked, "{content}");
        let external = check(&repo, ResultSource::WorkTree, Origin::External);
        assert!(!external.level(Level::Scope).blocking);
        assert_eq!(external.level(Level::Scope).status, Status::Fail);
    }
}

fn renamed(ours_renames: bool) -> Repo {
    let edited = LINES.replace("two", "TWO");
    let other = LINES.replace("two", "2");
    let kept: [(&str, Option<&str>); 1] = [("a.txt", Some(&edited))];
    let moved: [(&str, Option<&str>); 2] = [("a.txt", None), ("b.txt", Some(&other))];
    let repo = Repo::new();
    if ours_renames {
        repo.diverge(&[("a.txt", LINES)], &moved, &kept);
    } else {
        repo.diverge(&[("a.txt", LINES)], &kept, &moved);
    }
    repo.merge_conflicting();
    repo
}

#[test]
fn a_modification_and_a_rename_with_edits_are_one_checked_conflict() {
    for (ours_renames, taken) in [(false, "TWO"), (true, "2")] {
        let repo = renamed(ours_renames);
        let merge = Merge::load(repo.path(), &state(&repo)).unwrap();
        let [file] = merge.files.as_slice() else {
            panic!("expected one conflict: {:?}", merge.files);
        };
        assert_eq!(
            (file.path.as_str(), file.kind),
            ("b.txt", ConflictKind::Content)
        );
        assert_eq!(file.other_paths, ["a.txt"]);
        let verdict = resolve(&repo, "b.txt", &LINES.replace("two", taken));
        let preservation = verdict.level(Level::Preservation);
        assert_eq!(preservation.status, Status::Pass, "{verdict:#?}");
        assert_eq!(preservation.changes[0].taken, Some(Take::Ours));
        assert!(!verdict.blocked, "{verdict:#?}");
        let lost = resolve(&repo, "b.txt", LINES);
        assert_eq!(lost.level(Level::Preservation).status, Status::Fail);
        let kept = resolve(&repo, "a.txt", LINES);
        assert_eq!(kept.level(Level::Scope).status, Status::Fail, "{kept:#?}");
    }
}

#[test]
fn index_content_hidden_from_status_is_still_verified() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let repo = conflicted();
        repo.git(&["add", "lib.rs"]);
        repo.git(&["update-index", flag, "lib.rs"]);
        repo.write("lib.rs", GOOD);
        let verdict = worktree(&repo);
        assert!(verdict.blocked, "{flag}: {verdict:#?}");
        std::fs::remove_file(repo.path().join("lib.rs")).unwrap();
        assert!(worktree(&repo).blocked, "{flag}");

        let repo = conflicted();
        let honest = resolve(&repo, "lib.rs", GOOD);
        assert!(!honest.blocked, "{flag}: {honest:#?}");
        repo.git(&["update-index", flag, "lib.rs"]);
        assert!(!worktree(&repo).blocked, "{flag}");
    }
}

#[test]
fn a_symlink_committed_in_place_of_a_text_conflict_is_refused() {
    let repo = conflicted();
    let target = repo.outside().join("target");
    std::fs::write(&target, GOOD).unwrap();
    let blob = repo.git(&["hash-object", "-w", target.to_str().unwrap()]);
    let info = format!("120000,{blob},lib.rs");
    repo.git(&["update-index", "--add", "--cacheinfo", &info]);
    repo.git(&["commit", "-q", "-m", "linked"]);
    let state = MergeState::from_revs(repo.path(), Operation::Merge, "HEAD^1", "HEAD^2").unwrap();
    let source = ResultSource::Commit("HEAD".to_string());
    let verdict = verify(repo.path(), &state, &source, Origin::Resolver).unwrap();
    assert!(verdict.blocked, "{verdict:#?}");
}

fn removed(repo: &Repo, path: &str) {
    repo.git(&["rm", "-q", "-f", path]);
    let verdict = worktree(repo);
    let scope = verdict.level(Level::Scope);
    assert_eq!(scope.status, Status::Fail, "{verdict:#?}");
    assert_eq!(scope.findings[0].path, path);
    assert!(verdict.blocked, "{verdict:#?}");
    let external = check(repo, ResultSource::WorkTree, Origin::External);
    assert!(!external.level(Level::Scope).blocking);
    assert_eq!(external.level(Level::Scope).status, Status::Fail);
}

#[test]
fn deleting_a_file_that_neither_side_removed_blocks_the_resolver() {
    removed(&conflicted(), "lib.rs");

    let repo = Repo::new();
    repo.diverge(
        &[("clean.txt", "a\n")],
        &[("new.txt", Some("ours\n"))],
        &[("new.txt", Some("theirs\n"))],
    );
    repo.merge_conflicting();
    removed(&repo, "new.txt");

    let repo = Repo::new();
    repo.diverge(
        &[("data.bin", "\0base\n")],
        &[("data.bin", Some("\0ours\n"))],
        &[("data.bin", Some("\0theirs\n"))],
    );
    repo.merge_conflicting();
    removed(&repo, "data.bin");

    removed(&renamed(false), "b.txt");

    let repo = conflicted();
    repo.git(&["rm", "-q", "-f", "lib.rs"]);
    repo.git(&["commit", "-q", "-m", "dropped"]);
    let state = MergeState::from_revs(repo.path(), Operation::Merge, "HEAD^1", "HEAD^2").unwrap();
    let source = ResultSource::Commit("HEAD".to_string());
    let verdict = verify(repo.path(), &state, &source, Origin::Resolver).unwrap();
    assert!(verdict.blocked, "{verdict:#?}");
}

#[test]
fn a_tracked_but_ignored_conflicted_file_dropped_from_the_index_is_absent() {
    let repo = conflicted();
    repo.write(".git/info/exclude", "lib.rs\n");
    repo.write("lib.rs", GOOD);
    repo.git(&["rm", "-q", "-f", "--cached", "lib.rs"]);
    let verdict = worktree(&repo);
    assert!(verdict.blocked, "{verdict:#?}");
    let scope = verdict.level(Level::Scope);
    assert_eq!(scope.findings[0].path, "lib.rs", "{verdict:#?}");
    let preservation = verdict.level(Level::Preservation);
    assert_eq!(preservation.status, Status::Fail, "{verdict:#?}");
}

#[test]
fn a_stray_marker_in_an_untracked_file_outside_the_conflict_still_fails_unresolved() {
    for origin in [Origin::Resolver, Origin::External] {
        let repo = conflicted();
        repo.write("stray.txt", "<<<<<<< stray\n");
        repo.write("lib.rs", GOOD);
        repo.git(&["add", "lib.rs"]);
        let verdict = check(&repo, ResultSource::WorkTree, origin);
        assert_eq!(
            verdict.level(Level::Unresolved).status,
            Status::Fail,
            "{verdict:#?}"
        );
    }
}

fn timed(repo: &Repo) -> (Verdict, Duration) {
    let started = Instant::now();
    let verdict = worktree(repo);
    (verdict, started.elapsed())
}

#[test]
fn many_leftover_markers_in_a_file_with_many_hunks_stay_fast() {
    let lines = |word: &str| -> String {
        (0..3000)
            .map(|number| format!("{word} {number}\na\nb\nc\nd\n"))
            .collect()
    };
    let repo = Repo::new();
    let (ours, theirs) = (lines("ours"), lines("theirs"));
    repo.diverge(
        &[("a.txt", &lines("base"))],
        &[("a.txt", Some(&ours))],
        &[("a.txt", Some(&theirs))],
    );
    repo.merge_conflicting();
    repo.write(
        "a.txt",
        &format!("{ours}{}", "<<<<<<< left\n".repeat(60_000)),
    );
    repo.git(&["add", "a.txt"]);
    let (verdict, elapsed) = timed(&repo);
    let report = verdict.level(Level::Unresolved);
    assert_eq!(report.findings.len() + report.omitted_findings, 60_000);
    assert_eq!(report.hunks.len(), 3000);
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
}

#[test]
fn many_findings_in_a_long_result_stay_fast() {
    let repo = conflicted();
    let repeated = "fn twice() {}\n".repeat(60_000);
    repo.write("lib.rs", &format!("{GOOD}{repeated}"));
    repo.git(&["add", "lib.rs"]);
    let (verdict, elapsed) = timed(&repo);
    let report = verdict.level(Level::Parse);
    assert_eq!(report.findings.len() + report.omitted_findings, 59_999);
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
}

#[test]
fn additions_whose_join_is_invalid_or_entangled_are_left_alone() {
    let rules = |path: &str, ours: &str, theirs: &str| {
        let text = format!("<<<<<<< ours\n{ours}||||||| base\n=======\n{theirs}>>>>>>> theirs\n");
        pre_resolve(&MarkedFile::parse(path, &text).unwrap())
    };
    assert_eq!(rules("a.toml", "x = 1\n", "x.y = 2\n"), []);
    assert_eq!(rules("a.md", "# A\ntext\n", "more\n"), []);
}
