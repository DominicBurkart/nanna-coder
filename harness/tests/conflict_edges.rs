#[path = "support/conflict_repo.rs"]
mod conflict_repo;

use conflict_repo::Repo;
use git2::Repository;
use nanna::conflict::{
    verify, ConflictError, ConflictKind, Level, Merge, MergeState, Operation, Origin, ResultSource,
    Status, Take, Verdict,
};

const BASE: &str = "fn keep() {}\n\nfn tail() {}\n";
const OURS: &str = "fn keep() {}\n\nfn ours() {}\n\nfn tail() {}\n";
const THEIRS: &str = "fn keep() {}\n\nfn theirs() {}\n\nfn tail() {}\n";

fn diverged(
    base: &[(&str, &str)],
    ours: &[(&str, Option<&str>)],
    theirs: &[(&str, Option<&str>)],
) -> Repo {
    let repo = Repo::new();
    repo.diverge(base, ours, theirs);
    repo
}

fn text_conflict() -> Repo {
    let repo = diverged(
        &[("lib.rs", BASE), ("dir/clean.txt", "a\n")],
        &[("lib.rs", Some(OURS))],
        &[("lib.rs", Some(THEIRS))],
    );
    repo.merge_conflicting();
    repo
}

fn binary_conflict() -> Repo {
    let repo = diverged(
        &[("blob.bin", "\0base")],
        &[("blob.bin", Some("\0ours"))],
        &[("blob.bin", Some("\0theirs"))],
    );
    repo.merge_conflicting();
    repo
}

fn state(repo: &Repo) -> MergeState {
    MergeState::from_revs(repo.path(), Operation::Merge, "main", "other").unwrap()
}

fn check(repo: &Repo, state: &MergeState, result: ResultSource) -> Verdict {
    verify(repo.path(), state, &result, Origin::Resolver).unwrap()
}

fn worktree(repo: &Repo) -> Verdict {
    check(repo, &state(repo), ResultSource::WorkTree)
}

fn reasons(verdict: &Verdict, level: Level) -> String {
    let found = &verdict.level(level).findings;
    found
        .iter()
        .map(|finding| finding.reason.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

fn kind_of(repo: &Repo) -> ConflictKind {
    let merge = Merge::load(repo.path(), &state(repo)).unwrap();
    merge.files[0].kind
}

fn unsupported(result: Result<MergeState, ConflictError>) -> String {
    result.unwrap_err().to_string()
}

fn gitlink(repo: &Repo, commit: &str, path: &str) {
    let info = format!("160000,{commit},{path}");
    repo.git(&["update-index", "--add", "--cacheinfo", &info]);
}

#[test]
fn states_that_cannot_be_verified_are_refused() {
    let repo = text_conflict();
    repo.git(&["merge", "--abort"]);
    repo.git(&["merge", "-q", "-X", "ours", "--no-edit", "other"]);
    let picked = MergeState::from_revs(repo.path(), Operation::CherryPick, "other", "main");
    assert!(unsupported(picked).contains("picking a merge commit"));
    let head = repo.git(&["rev-parse", "HEAD"]);
    repo.write(".git/MERGE_HEAD", &format!("{head}\n{head}\n"));
    assert!(unsupported(MergeState::detect(repo.path())).contains("octopus"));
    std::fs::remove_file(repo.path().join(".git/MERGE_HEAD")).unwrap();
    std::fs::create_dir(repo.path().join(".git/rebase-merge")).unwrap();
    assert!(unsupported(MergeState::detect(repo.path())).contains("no merge"));
}

#[test]
fn a_bare_repository_has_no_worktree_to_verify() {
    let repo = text_conflict();
    let bare = repo.outside().join("bare");
    let target = bare.to_str().unwrap();
    repo.git(&["clone", "-q", "--bare", ".", target]);
    let refused = verify(
        &bare,
        &state(&repo),
        &ResultSource::WorkTree,
        Origin::Resolver,
    );
    assert!(refused
        .unwrap_err()
        .to_string()
        .contains("without a worktree"));
}

#[test]
fn unusual_conflicts_are_classified_rather_than_merged_as_text() {
    let big = "x".repeat(9 * 1024 * 1024);
    let (first, second) = (format!("{big}1\n"), format!("{big}2\n"));
    let repo = diverged(
        &[("big.txt", &big)],
        &[("big.txt", Some(&first))],
        &[("big.txt", Some(&second))],
    );
    assert_eq!(kind_of(&repo), ConflictKind::TooLarge);
    let repo = diverged(
        &[("a.txt", "one\ntwo\nthree\nfour\n")],
        &[("a.txt", None), ("b.txt", Some("one\ntwo\nthree\nfour\n"))],
        &[("a.txt", None), ("c.txt", Some("one\ntwo\nthree\nfour\n"))],
    );
    assert_eq!(kind_of(&repo), ConflictKind::Structural);
    assert_eq!(
        worktree(&repo).level(Level::Preservation).status,
        Status::NotRun
    );

    let repo = Repo::new();
    let first = repo.commit("base");
    let second = repo.commit("second");
    repo.git(&["checkout", "-q", "-b", "other"]);
    gitlink(&repo, &first, "sub");
    repo.git(&["commit", "-q", "-m", "theirs"]);
    repo.git(&["checkout", "-q", "-f", "main"]);
    gitlink(&repo, &second, "sub");
    repo.git(&["commit", "-q", "-m", "ours"]);
    assert_eq!(kind_of(&repo), ConflictKind::Special);
}

#[test]
fn a_marker_run_too_long_to_reproduce_is_an_error() {
    let run = format!("{}\n", "<".repeat(70_000));
    let ours = format!("{run}ours\n");
    let repo = diverged(
        &[("a.txt", "base\n")],
        &[("a.txt", Some(&ours))],
        &[("a.txt", Some("theirs\n"))],
    );
    let refused = Merge::load(repo.path(), &state(&repo)).unwrap_err();
    assert!(refused.to_string().contains("marker run"));
}

#[test]
fn a_root_commit_can_be_cherry_picked_onto_an_empty_base() {
    let repo = Repo::new();
    repo.write("a.txt", "ours\n");
    repo.commit("ours");
    repo.git(&["checkout", "-q", "--orphan", "other"]);
    repo.write("a.txt", "theirs\n");
    repo.commit("theirs");
    let state = MergeState::from_revs(repo.path(), Operation::CherryPick, "main", "other").unwrap();
    assert_eq!(state.base, None);
    let merge = Merge::load(repo.path(), &state).unwrap();
    assert_eq!(merge.files[0].kind, ConflictKind::AddAdd);
}

#[test]
fn committed_results_that_cannot_be_read_are_never_passed() {
    let repo = text_conflict();
    let state = state(&repo);
    repo.git(&["merge", "--abort"]);
    let head = repo.git(&["rev-parse", "HEAD"]);
    let commit = |message: &str| {
        repo.git(&["commit", "-q", "-m", message]);
        check(&repo, &state, ResultSource::Commit("HEAD".to_string()))
    };
    repo.git(&["rm", "-q", "lib.rs"]);
    let removed = commit("removed");
    assert!(reasons(&removed, Level::Preservation).contains("removes the file"));
    repo.write("lib.rs", &"x".repeat(9 * 1024 * 1024));
    repo.git(&["add", "lib.rs"]);
    let oversized = commit("oversized");
    assert!(reasons(&oversized, Level::Unresolved).contains("could not be read"));
    repo.git(&["rm", "-q", "--cached", "lib.rs"]);
    gitlink(&repo, &head, "lib.rs");
    let link = commit("link");
    assert!(reasons(&link, Level::Unresolved).contains("could not be read"));
}

#[cfg(unix)]
#[test]
fn a_committed_path_that_is_not_utf8_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let repo = text_conflict();
    let git = Repository::open(repo.path()).unwrap();
    let head = git.head().unwrap().peel_to_commit().unwrap();
    let mut builder = git.treebuilder(None).unwrap();
    let blob = git.blob(b"x").unwrap();
    let name = std::ffi::OsStr::from_bytes(b"\xff");
    builder.insert(name, blob, 0o100_644).unwrap();
    let tree = git.find_tree(builder.write().unwrap()).unwrap();
    let signature = git.signature().unwrap();
    let id = git
        .commit(None, &signature, &signature, "odd", &tree, &[&head])
        .unwrap();
    let source = ResultSource::Commit(id.to_string());
    let refused = verify(repo.path(), &state(&repo), &source, Origin::Resolver);
    assert!(refused.unwrap_err().to_string().contains("not UTF-8"));
}

#[test]
fn markers_and_index_damage_outside_the_conflict_are_reported() {
    let repo = text_conflict();
    repo.write("dir/clean.txt", "<<<<<<< stray\n");
    repo.write("added.txt", "new\n");
    repo.git(&["add", "dir/clean.txt", "added.txt"]);
    let verdict = worktree(&repo);
    assert!(reasons(&verdict, Level::Unresolved).contains("conflict marker"));
    assert!(reasons(&verdict, Level::Scope).contains("added outside the conflict"));
    let git = Repository::open(repo.path()).unwrap();
    let mut index = git.index().unwrap();
    let mut entry = index.get_path("added.txt".as_ref(), 0).unwrap();
    index.remove_path("added.txt".as_ref()).unwrap();
    entry.flags = (entry.flags & 0x0fff) | (2 << 12);
    index.add(&entry).unwrap();
    index.write().unwrap();
    assert!(reasons(&worktree(&repo), Level::Scope).contains("unmerged although"));
}

#[test]
fn resolved_text_is_checked_for_encoding_duplicates_and_losses() {
    let repo = text_conflict();
    std::fs::write(repo.path().join("lib.rs"), [0xff, b'\n']).unwrap();
    repo.git(&["add", "lib.rs"]);
    assert!(reasons(&worktree(&repo), Level::Parse).contains("not UTF-8"));
    repo.write(
        "lib.rs",
        "fn keep() {}\nfn ours() {}\nfn ours() {}\nfn theirs() {}\nfn tail() {}\n",
    );
    repo.git(&["add", "lib.rs"]);
    assert!(reasons(&worktree(&repo), Level::Parse).contains("duplicate definition"));
    repo.write("lib.rs", "");
    repo.git(&["add", "lib.rs"]);
    let emptied = worktree(&repo);
    assert!(reasons(&emptied, Level::Preservation).contains("kept line is missing"));
}

#[test]
fn a_removed_definition_that_returns_is_named() {
    let repo = diverged(
        &[("lib.rs", "fn keep() {}\n\nfn gone() {}\n\nfn tail() {}\n")],
        &[(
            "lib.rs",
            Some("fn keep() {}\n\nfn ours() {}\n\nfn tail() {}\n"),
        )],
        &[(
            "lib.rs",
            Some("fn keep() {}\n\nfn gone() {}\nfn theirs() {}\n\nfn tail() {}\n"),
        )],
    );
    repo.merge_conflicting();
    repo.write("lib.rs", "fn gone() {}\n\nfn ours() {}\n\nfn theirs() {}\n");
    repo.git(&["add", "lib.rs"]);
    let text = reasons(&worktree(&repo), Level::Preservation);
    assert!(text.contains("removed definition is back"), "{text}");
}

#[test]
fn an_edit_that_changes_the_context_after_a_region_is_still_reported() {
    let lines = |middle: &str| format!("a\nb\nc\nd\n{middle}\ne\nf\ng\nh\n");
    let repo = diverged(
        &[("a.txt", &lines("base"))],
        &[("a.txt", Some(&lines("ours")))],
        &[("a.txt", Some(&lines("theirs")))],
    );
    repo.merge_conflicting();
    repo.write("a.txt", "a\nb\nc\nd\nmixed\nz\n");
    repo.git(&["add", "a.txt"]);
    let text = reasons(&worktree(&repo), Level::Preservation);
    assert!(text.contains("added line is missing"), "{text}");
}

#[test]
fn keeping_the_modified_side_of_a_modify_delete_is_parsed() {
    let repo = diverged(
        &[("lib.rs", BASE)],
        &[("lib.rs", Some(OURS))],
        &[("lib.rs", None)],
    );
    repo.merge_conflicting();
    repo.git(&["add", "lib.rs"]);
    assert_eq!(worktree(&repo).level(Level::Parse).status, Status::Pass);
}

#[test]
fn an_unmerged_binary_is_judged_by_what_the_worktree_holds() {
    let repo = binary_conflict();
    let taken = |verdict: &Verdict| verdict.level(Level::Preservation).changes.first().cloned();
    let ours = taken(&worktree(&repo)).unwrap();
    assert_eq!(ours.taken, Some(Take::Ours));
    std::fs::remove_file(repo.path().join("blob.bin")).unwrap();
    let removed = reasons(&worktree(&repo), Level::Preservation);
    assert!(removed.contains("neither side"), "{removed}");
    std::fs::create_dir(repo.path().join("blob.bin")).unwrap();
    let unreadable = reasons(&worktree(&repo), Level::Preservation);
    assert!(unreadable.contains("could not be read"), "{unreadable}");
    std::fs::remove_dir(repo.path().join("blob.bin")).unwrap();
    repo.git(&["checkout", "--theirs", "blob.bin"]);
    repo.git(&["add", "blob.bin"]);
    let theirs = taken(&worktree(&repo)).unwrap();
    assert_eq!(theirs.taken, Some(Take::Theirs));
}

#[test]
fn taken_sides_beyond_the_change_limit_are_counted() {
    let names: Vec<String> = (0..101).map(|number| format!("{number}.bin")).collect();
    let all = |text: &'static str| {
        names
            .iter()
            .map(|name| (name.as_str(), Some(text)))
            .collect::<Vec<_>>()
    };
    let base: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "\0base")).collect();
    let repo = diverged(&base, &all("\0ours"), &all("\0theirs"));
    repo.merge_conflicting();
    let verdict = worktree(&repo);
    let report = verdict.level(Level::Preservation);
    assert_eq!((report.changes.len(), report.omitted_changes), (100, 1));
}

#[test]
fn verifying_a_merge_without_conflicts_checks_no_file() {
    let repo = text_conflict();
    repo.git(&["merge", "--abort"]);
    let state = MergeState::from_revs(repo.path(), Operation::Merge, "main", "main").unwrap();
    let verdict = check(&repo, &state, ResultSource::Commit("main".to_string()));
    let reason = verdict.level(Level::Parse).reason.clone();
    assert_eq!(reason.as_deref(), Some("no conflicted files"));
}
