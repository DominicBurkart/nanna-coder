#[allow(dead_code)]
#[path = "support/conflict_repo.rs"]
mod conflict_repo;

use conflict_repo::Repo;
use nanna::conflict::{verify, Level, MergeState, Operation, Origin, ResultSource};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

const HUNKS: usize = 1500;
const LOST: usize = 3000;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(pointer, layout);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn hunks(word: &str) -> String {
    (0..HUNKS)
        .map(|number| format!("{word} {number}\na\nb\nc\nd\n"))
        .collect()
}

#[test]
fn lost_lines_that_no_hunk_owns_are_not_copied_into_every_hunk() {
    let tail: String = (0..LOST)
        .map(|number| format!("shared line number {number}\n"))
        .collect();
    let file = |word: &str| format!("{}{tail}", hunks(word));
    let repo = Repo::new();
    repo.diverge(
        &[("a.txt", &file("base"))],
        &[("a.txt", Some(&file("ours")))],
        &[("a.txt", Some(&file("theirs")))],
    );
    repo.merge_conflicting();
    repo.write("a.txt", &hunks("mine"));
    repo.git(&["add", "a.txt"]);
    let state = MergeState::from_revs(repo.path(), Operation::Merge, "main", "other").unwrap();

    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let verdict = verify(
        repo.path(),
        &state,
        &ResultSource::WorkTree,
        Origin::Resolver,
    )
    .unwrap();
    let used = PEAK.load(Ordering::Relaxed) - before;

    let report = verdict.level(Level::Preservation);
    assert_eq!(report.hunks.len(), HUNKS);
    assert_eq!(
        report.findings.len() + report.omitted_findings,
        LOST + 2 * HUNKS
    );
    let first = &report.changes[0];
    assert_eq!(first.dropped.len(), 20);
    assert_eq!(first.dropped[..2], ["ours 0", "shared line number 0"]);
    assert_eq!(first.omitted_lines, LOST + 2 - 20);
    assert!(used < 64 << 20, "{used} bytes");
}
