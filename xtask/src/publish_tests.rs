use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use serde_json::json;

use super::*;
use crate::state::Approval;
use crate::version::ReleaseKind;

const RC: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "ffffffffffffffffffffffffffffffffffffffff";
const NOTES: &str = "# nanna 0.1.0\n";
const ORDER: [&str; 3] = ["nanna-model", "nanna-effects", "nanna"];

#[derive(Default)]
struct World {
    log: RefCell<Vec<String>>,
    failing: RefCell<Vec<String>>,
    answers: RefCell<Vec<(String, String)>>,
    tagged: Cell<bool>,
    released: Cell<bool>,
    index: RefCell<BTreeSet<String>>,
    uploads: RefCell<Vec<String>>,
    uploading: RefCell<Option<String>>,
    lag: Cell<usize>,
}

impl World {
    fn fail(&self, prefix: &str) {
        self.failing.borrow_mut().push(prefix.to_string());
    }

    fn answer(&self, prefix: &str, stdout: &str) {
        let pair = (prefix.to_string(), stdout.to_string());
        self.answers.borrow_mut().insert(0, pair);
    }

    fn ran(&self, prefix: &str) -> Vec<String> {
        let log = self.log.borrow();
        log.iter()
            .filter(|line| line.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn published(&self) -> Vec<String> {
        self.ran("cargo publish")
            .iter()
            .map(|line| line.rsplit(' ').next().unwrap().to_string())
            .collect()
    }

    fn serve(&self, url: &str) -> String {
        let name = url.rsplit('/').next().unwrap().to_string();
        if self.uploading.borrow().as_ref() == Some(&name) {
            if self.lag.get() == 0 {
                self.index.borrow_mut().insert(name.clone());
                self.uploading.borrow_mut().take();
            } else {
                self.lag.set(self.lag.get() - 1);
            }
        }
        if self.index.borrow().contains(&name) {
            "{\"vers\":\"0.1.0\",\"yanked\":false}\n\n200".to_string()
        } else {
            "\n404".to_string()
        }
    }
}

fn metadata() -> String {
    let package = |name: &str, deps: &[&str]| {
        let deps: Vec<_> = deps
            .iter()
            .map(|d| json!({"name": d, "req": "^0.1.0", "kind": null, "path": "/w"}))
            .collect();
        json!({"name": name, "version": "0.1.0", "publish": null, "dependencies": deps})
    };
    json!({"packages": [
        package("nanna", &["nanna-effects", "nanna-model"]),
        package("nanna-effects", &["nanna-model"]),
        package("nanna-model", &[]),
    ]})
    .to_string()
}

impl Runner for World {
    fn run(&self, _dir: &Path, program: &str, args: &[String]) -> Outcome {
        let line = format!("{program} {}", args.join(" "));
        self.log.borrow_mut().push(line.clone());
        let last = args.last().cloned().unwrap_or_default();
        let mut success = !self.failing.borrow().iter().any(|p| line.starts_with(p));
        let scripted = self
            .answers
            .borrow()
            .iter()
            .find(|(prefix, _)| line.starts_with(prefix))
            .map(|(_, stdout)| stdout.clone());
        let stdout = match scripted {
            Some(stdout) => stdout,
            None if line.starts_with("git rev-parse --verify --quiet") => {
                success = self.tagged.get();
                String::new()
            }
            None if line.starts_with("git rev-parse") => format!("{RC}\n"),
            None if line.starts_with("git tag -s") => {
                self.tagged.set(success);
                String::new()
            }
            None if line.starts_with("cargo metadata") => metadata(),
            None if line.starts_with("cargo package --list") => {
                "Cargo.toml\nLICENSE-APACHE\nLICENSE-MIT\n".to_string()
            }
            None if line.starts_with("cargo publish") => {
                if success {
                    self.uploads.borrow_mut().push(last.clone());
                    *self.uploading.borrow_mut() = Some(last);
                }
                String::new()
            }
            None if line.starts_with("curl") => self.serve(&last),
            None if line.starts_with("gh release view") => {
                success = self.released.get();
                String::new()
            }
            None if line.starts_with("gh release create") => {
                self.released.set(success);
                String::new()
            }
            None => String::new(),
        };
        Outcome {
            success,
            output: format!("{line}: {stdout}"),
            stdout,
        }
    }
}

struct Instantly(Instant, Cell<Duration>);

impl Clock for Instantly {
    fn now(&self) -> Instant {
        self.0 + self.1.get()
    }

    fn sleep(&self, duration: Duration) {
        self.1.set(self.1.get() + duration);
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    world: World,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Fixture {
            dir,
            world: World::default(),
        };
        fs::create_dir_all(fixture.path("bench")).unwrap();
        fs::write(fixture.path("release.md"), NOTES).unwrap();
        fixture.summary(RC);
        fixture.save(&fixture.approved());
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("releases/0.1.0").join(name)
    }

    fn summary(&self, commit: &str) {
        let text = json!({"schema": 1, "nanna_commit": commit}).to_string();
        fs::write(self.path("bench/summary.json"), text).unwrap();
    }

    fn approved(&self) -> State {
        let mut state = State::start(
            Version::new(0, 1, 0),
            ReleaseKind::Minor,
            RC,
            &["nanna", "nanna-effects", "nanna-model"],
        )
        .unwrap();
        state.advance(Phase::Benched).unwrap();
        state.advance(Phase::Reported).unwrap();
        state
            .approve(Approval {
                user: "maintainer".to_string(),
                release_md_sha256: sha256_hex(NOTES.as_bytes()),
                rc_commit: RC.to_string(),
            })
            .unwrap();
        state
    }

    fn save(&self, state: &State) {
        state.save(&self.path("state.toml")).unwrap();
    }

    fn state(&self) -> State {
        State::load(&self.path("state.toml")).unwrap()
    }

    fn drive(&self, dry_run: bool, mut input: &mut dyn BufRead) -> (Result<(), String>, String) {
        let options = Options {
            version: Version::new(0, 1, 0),
            root: self.dir.path().to_path_buf(),
            checkout: self.dir.path().to_path_buf(),
            dry_run,
        };
        let clock = Instantly(Instant::now(), Cell::new(Duration::ZERO));
        let mut env = Env {
            runner: &self.world,
            clock: &clock,
            input: &mut input,
        };
        let mut out = Vec::new();
        let result = publish(&options, &mut env, &mut out).map_err(|e| e.to_string());
        (result, String::from_utf8(out).unwrap())
    }

    fn confirmed(&self) -> (Result<(), String>, String) {
        self.drive(false, &mut "publish 0.1.0\n".as_bytes())
    }

    fn assert_nothing_irreversible(&self) {
        for prefix in ["cargo publish", "git push", "gh release create"] {
            assert_eq!(self.world.ran(prefix), Vec::<String>::new());
        }
    }

    fn refused(&self, reason: &str) {
        let (result, _) = self.confirmed();
        let error = result.unwrap_err();
        assert!(error.contains(reason), "{error}");
        self.assert_nothing_irreversible();
        assert_eq!(self.world.ran("git tag -s"), Vec::<String>::new());
    }
}

#[test]
fn a_confirmed_publish_runs_every_step_in_order() {
    let fixture = Fixture::new();
    fixture.world.lag.set(2);
    let (result, text) = fixture.confirmed();
    assert_eq!(result, Ok(()));
    assert_eq!(fixture.world.published(), ORDER);
    let log = fixture.world.log.borrow().clone();
    let at = |prefix: &str| log.iter().position(|l| l.starts_with(prefix)).unwrap();
    let steps = [
        "cargo deny",
        "cargo package --workspace",
        "cargo metadata",
        "git tag -s",
        "git tag -v",
        "cargo publish",
        "git push origin refs/tags/v0.1.0",
        "gh release create v0.1.0 --verify-tag",
    ];
    assert!(steps.windows(2).all(|w| at(w[0]) < at(w[1])), "{log:#?}");
    let state = fixture.state();
    assert_eq!(state.phase, Phase::Published);
    assert!(state.remaining().is_empty());
    assert!(text.contains("released 0.1.0"));
}

#[test]
fn a_dry_run_plans_without_tagging_publishing_or_saving() {
    let fixture = Fixture::new();
    fixture
        .world
        .index
        .borrow_mut()
        .insert("nanna-model".into());
    let (result, text) = fixture.drive(true, &mut "".as_bytes());
    assert_eq!(result, Ok(()));
    fixture.assert_nothing_irreversible();
    assert!(fixture.world.ran("git tag").is_empty());
    assert_eq!(fixture.state(), fixture.approved());
    assert!(text.contains("skip, already on crates.io: nanna-model"));
    assert!(text.contains("cargo publish nanna-effects"));
    assert!(text.contains("dry run: nothing was tagged"));
}

#[test]
fn anything_but_the_exact_phrase_publishes_nothing() {
    for answer in ["", "y\n", "publish 0.2.0\n"] {
        let fixture = Fixture::new();
        let (result, _) = fixture.drive(false, &mut answer.as_bytes());
        assert!(result.unwrap_err().contains("not confirmed"));
        fixture.assert_nothing_irreversible();
        assert_eq!(fixture.state().phase, Phase::Approved);
    }
}

#[test]
fn an_unreadable_answer_publishes_nothing() {
    let fixture = Fixture::new();
    let (result, _) = fixture.drive(false, &mut b"\xff\n".as_slice());
    assert!(result.unwrap_err().contains("not confirmed"));
    fixture.assert_nothing_irreversible();
}

#[test]
fn every_identity_mismatch_aborts() {
    let head = Fixture::new();
    head.world.answer("git rev-parse --verify HEAD", OTHER);
    head.refused("HEAD is ffff");

    let tag = Fixture::new();
    tag.world
        .answer("git rev-parse --verify refs/tags/v0.1.0-rc.1", OTHER);
    tag.refused("v0.1.0-rc.1 is ffff");

    let bench = Fixture::new();
    bench.summary(OTHER);
    bench.refused("the benchmarked commit is ffff");

    let notes = Fixture::new();
    fs::write(notes.path("release.md"), "edited").unwrap();
    notes.refused("release.md changed since approval");

    let approval = Fixture::new();
    let mut state = approval.approved();
    state.approval.as_mut().unwrap().rc_commit = OTHER.to_string();
    approval.save(&state);
    approval.refused("the approved commit is ffff");

    let dirty = Fixture::new();
    dirty.world.answer("git status", "?? stray.rs\n");
    dirty.refused("?? stray.rs");
}

#[test]
fn missing_or_unusable_records_abort() {
    let no_state = Fixture::new();
    fs::remove_file(no_state.path("state.toml")).unwrap();
    no_state.refused("state.toml");
    assert!(no_state.world.log.borrow().is_empty());

    let no_notes = Fixture::new();
    fs::remove_file(no_notes.path("release.md")).unwrap();
    no_notes.refused("cannot read");

    let bad_summary = Fixture::new();
    fs::write(bad_summary.path("bench/summary.json"), "{}").unwrap();
    bad_summary.refused("no usable nanna_commit");

    let unapproved = Fixture::new();
    let mut state = unapproved.approved();
    state.approval = None;
    unapproved.save(&state);
    unapproved.refused("not approved");

    let early = Fixture::new();
    let mut state = early.approved();
    state.phase = Phase::Reported;
    early.save(&state);
    early.refused("not approved (phase Reported)");

    let other = Fixture::new();
    let mut state = other.approved();
    state.rc_tag = "v9.0.0-rc.1".to_string();
    other.save(&state);
    other.refused("candidate tag v9.0.0-rc.1");

    let extra = Fixture::new();
    let mut state = extra.approved();
    state.crates.insert("ghost".to_string(), false);
    extra.save(&state);
    extra.refused("state.toml lists crates [ghost,");
}

#[test]
fn a_failing_preflight_step_aborts() {
    for (command, reason) in [
        ("cargo deny", "release gates failed"),
        ("cargo metadata", "`cargo metadata"),
        ("cargo package --list", "`cargo package --list"),
        ("git ls-remote", "`git ls-remote"),
        ("gh auth status", "`gh auth status"),
        ("curl", "cannot read the crates.io index"),
        ("git tag -s", "`git tag -s"),
    ] {
        let fixture = Fixture::new();
        fixture.world.fail(command);
        let (result, _) = fixture.confirmed();
        let error = result.unwrap_err();
        assert!(error.contains(reason), "{error}");
        fixture.assert_nothing_irreversible();
    }
}

#[test]
fn an_unverifiable_signature_aborts_before_publishing() {
    let fixture = Fixture::new();
    fixture.world.fail("git tag -v");
    let (result, _) = fixture.confirmed();
    assert!(result.unwrap_err().contains("`git tag -v v0.1.0` failed"));
    fixture.assert_nothing_irreversible();
}

#[test]
fn an_existing_tag_is_reused_only_on_the_candidate() {
    let same = Fixture::new();
    same.world.tagged.set(true);
    assert_eq!(same.confirmed().0, Ok(()));
    assert!(same.world.ran("git tag -s").is_empty());

    let moved = Fixture::new();
    moved.world.tagged.set(true);
    moved
        .world
        .answer("git rev-parse --verify refs/tags/v0.1.0^", OTHER);
    moved.refused("v0.1.0 is ffff");
}

#[test]
fn a_remote_tag_must_already_point_at_the_candidate() {
    let annotated = Fixture::new();
    let listed = format!("{OTHER}\trefs/tags/v0.1.0\n{RC}\trefs/tags/v0.1.0^{{}}\n");
    annotated.world.answer("git ls-remote", &listed);
    assert_eq!(annotated.confirmed().0, Ok(()));

    let moved = Fixture::new();
    let listed = format!("{OTHER}\trefs/tags/v0.1.0\n");
    moved.world.answer("git ls-remote", &listed);
    moved.refused("v0.1.0 on origin is ffff");
}

#[test]
fn a_package_without_a_license_text_aborts() {
    let fixture = Fixture::new();
    fixture
        .world
        .answer("cargo package --list", "LICENSE-MIT\n");
    fixture.refused("does not contain LICENSE-APACHE");
}

#[test]
fn a_checkout_that_changes_after_confirmation_stops_the_publish() {
    struct Meddling<'a>(&'a World, &'a [u8]);

    impl io::Read for Meddling<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.answer("git status", " M Cargo.toml\n");
            self.1.read(buffer)
        }
    }

    let fixture = Fixture::new();
    let mut input = io::BufReader::new(Meddling(&fixture.world, b"publish 0.1.0\n"));
    let (result, _) = fixture.drive(false, &mut input);
    assert!(result.unwrap_err().contains("uncommitted"));
    fixture.assert_nothing_irreversible();
}

#[test]
fn a_failed_publish_keeps_progress_and_a_rerun_resumes() {
    let fixture = Fixture::new();
    fixture
        .world
        .fail("cargo publish --locked --registry crates-io -p nanna-effects");
    let (result, _) = fixture.confirmed();
    assert!(result.unwrap_err().contains("cargo publish"));
    let state = fixture.state();
    assert_eq!(state.phase, Phase::Publishing);
    assert_eq!(state.remaining(), ["nanna", "nanna-effects"]);
    assert!(fixture.world.ran("git push").is_empty());

    fixture.world.failing.borrow_mut().clear();
    fixture.world.log.borrow_mut().clear();
    let (result, text) = fixture.confirmed();
    assert_eq!(result, Ok(()));
    assert_eq!(fixture.world.published(), ["nanna-effects", "nanna"]);
    assert!(text.contains("nanna-model 0.1.0 is already on crates.io"));
}

#[test]
fn a_crate_that_never_reaches_the_index_is_not_marked() {
    let fixture = Fixture::new();
    fixture.world.lag.set(usize::MAX);
    let (result, _) = fixture.confirmed();
    assert!(result.unwrap_err().contains("did not appear"));
    assert_eq!(fixture.state().remaining().len(), 3);
    assert_eq!(fixture.world.published(), ["nanna-model"]);
}

#[test]
fn a_failure_after_the_crates_are_up_is_resumed_without_republishing() {
    for command in ["git push", "gh release create"] {
        let fixture = Fixture::new();
        fixture.world.fail(command);
        assert!(fixture.confirmed().0.unwrap_err().contains(command));
        assert_eq!(fixture.state().phase, Phase::Publishing);
        fixture.world.failing.borrow_mut().clear();
        fixture.world.log.borrow_mut().clear();
        assert_eq!(fixture.confirmed().0, Ok(()));
        assert!(fixture.world.published().is_empty());
        assert_eq!(fixture.state().phase, Phase::Published);
    }
}

#[test]
fn an_existing_github_release_is_left_alone() {
    let fixture = Fixture::new();
    fixture.world.released.set(true);
    let (result, text) = fixture.confirmed();
    assert_eq!(result, Ok(()));
    assert!(fixture.world.ran("gh release create").is_empty());
    assert!(text.contains("already exists"));
}

#[test]
fn a_published_release_does_nothing() {
    let fixture = Fixture::new();
    assert_eq!(fixture.confirmed().0, Ok(()));
    fixture.world.log.borrow_mut().clear();
    let (result, text) = fixture.confirmed();
    assert_eq!(result, Ok(()));
    assert!(text.contains("0.1.0 is already published"));
    assert!(fixture.world.log.borrow().is_empty());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn every_crate_is_uploaded_exactly_once_however_often_it_is_interrupted(
        failures in proptest::collection::vec(0usize..3, 0..4),
    ) {
        let fixture = Fixture::new();
        for broken in failures {
            fixture.world.failing.borrow_mut().clear();
            fixture.world.fail(&format!(
                "cargo publish --locked --registry crates-io -p {}",
                ORDER[broken]
            ));
            let _ = fixture.confirmed();
        }
        fixture.world.failing.borrow_mut().clear();
        prop_assert_eq!(fixture.confirmed().0, Ok(()));
        let mut uploads = fixture.world.uploads.borrow().clone();
        uploads.sort();
        prop_assert_eq!(uploads, vec!["nanna", "nanna-effects", "nanna-model"]);
    }
}
