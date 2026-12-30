use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::version::{ReleaseKind, Version};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Started,
    Benched,
    Reported,
    Approved,
    Publishing,
    Published,
}

impl Phase {
    pub fn next(self) -> Option<Phase> {
        match self {
            Phase::Started => Some(Phase::Benched),
            Phase::Benched => Some(Phase::Reported),
            Phase::Reported => Some(Phase::Approved),
            Phase::Approved => Some(Phase::Publishing),
            Phase::Publishing => Some(Phase::Published),
            Phase::Published => None,
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Phase::Started => "run the Lite benchmark on the rc commit, then record the bench",
            Phase::Benched => "write the report and release notes",
            Phase::Reported => "review the page locally, then approve it",
            Phase::Approved => "start publishing",
            Phase::Publishing => "finish publishing the remaining crates",
            Phase::Published => "nothing left to do",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub user: String,
    pub release_md_sha256: String,
    pub rc_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub version: Version,
    pub kind: ReleaseKind,
    pub rc_commit: String,
    pub rc_tag: String,
    pub phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
    pub crates: BTreeMap<String, bool>,
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("cannot read or write {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} is not a valid release state: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{0} is not a 40 character lowercase hex commit")]
    BadCommit(String),
    #[error("{0} is not a 64 character lowercase hex sha256")]
    BadDigest(String),
    #[error("cannot move from {from:?} to {to:?}")]
    BadTransition { from: Phase, to: Phase },
    #[error("approval is for commit {approved}, but the release candidate is {rc}")]
    ApprovalCommitMismatch { approved: String, rc: String },
    #[error("{0} is not a crate of this release")]
    UnknownCrate(String),
    #[error("crates are only marked while publishing, not in {0:?}")]
    NotPublishing(Phase),
    #[error("cannot finish: still unpublished: {0}")]
    Unpublished(String),
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn state_path(root: &Path, version: Version) -> PathBuf {
    root.join("releases")
        .join(version.to_string())
        .join("state.toml")
}

impl State {
    pub fn start(
        version: Version,
        kind: ReleaseKind,
        rc_commit: &str,
        crates: &[&str],
    ) -> Result<State, StateError> {
        if !is_lower_hex(rc_commit, 40) {
            return Err(StateError::BadCommit(rc_commit.to_string()));
        }
        Ok(State {
            version,
            kind,
            rc_commit: rc_commit.to_string(),
            rc_tag: format!("{}-rc.1", version.tag()),
            phase: Phase::Started,
            approval: None,
            crates: crates.iter().map(|c| (c.to_string(), false)).collect(),
        })
    }

    pub fn advance(&mut self, to: Phase) -> Result<(), StateError> {
        let allowed =
            self.phase.next() == Some(to) && !matches!(to, Phase::Approved | Phase::Published);
        if !allowed {
            return Err(StateError::BadTransition {
                from: self.phase,
                to,
            });
        }
        self.phase = to;
        Ok(())
    }

    pub fn approve(&mut self, approval: Approval) -> Result<(), StateError> {
        if self.phase != Phase::Reported {
            return Err(StateError::BadTransition {
                from: self.phase,
                to: Phase::Approved,
            });
        }
        if !is_lower_hex(&approval.release_md_sha256, 64) {
            return Err(StateError::BadDigest(approval.release_md_sha256));
        }
        if approval.rc_commit != self.rc_commit {
            return Err(StateError::ApprovalCommitMismatch {
                approved: approval.rc_commit,
                rc: self.rc_commit.clone(),
            });
        }
        self.approval = Some(approval);
        self.phase = Phase::Approved;
        Ok(())
    }

    pub fn mark_published(&mut self, name: &str) -> Result<(), StateError> {
        if self.phase != Phase::Publishing {
            return Err(StateError::NotPublishing(self.phase));
        }
        match self.crates.get_mut(name) {
            Some(done) => {
                *done = true;
                Ok(())
            }
            None => Err(StateError::UnknownCrate(name.to_string())),
        }
    }

    pub fn remaining(&self) -> Vec<&str> {
        self.crates
            .iter()
            .filter(|(_, done)| !**done)
            .map(|(name, _)| name.as_str())
            .collect()
    }

    pub fn finish(&mut self) -> Result<(), StateError> {
        if self.phase != Phase::Publishing {
            return Err(StateError::BadTransition {
                from: self.phase,
                to: Phase::Published,
            });
        }
        let remaining = self.remaining();
        if !remaining.is_empty() {
            return Err(StateError::Unpublished(remaining.join(", ")));
        }
        self.phase = Phase::Published;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<State, StateError> {
        let text = fs::read_to_string(path).map_err(|source| StateError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        toml::from_str(&text).map_err(|error| StateError::Parse {
            path: path.to_path_buf(),
            message: error.message().to_string(),
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), StateError> {
        let io_error = |source| StateError::Io {
            path: path.to_path_buf(),
            source,
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let text = toml::to_string_pretty(self).expect("state serialises to toml");
        let staged = path.with_extension("toml.tmp");
        fs::write(&staged, text)
            .and_then(|()| fs::rename(&staged, path))
            .map_err(io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn fresh() -> State {
        State::start(
            Version::new(0, 1, 0),
            ReleaseKind::Minor,
            COMMIT,
            &["nanna", "nanna-effects"],
        )
        .unwrap()
    }

    fn approval() -> Approval {
        Approval {
            user: "dominic".to_string(),
            release_md_sha256: DIGEST.to_string(),
            rc_commit: COMMIT.to_string(),
        }
    }

    fn at_publishing() -> State {
        let mut state = fresh();
        state.advance(Phase::Benched).unwrap();
        state.advance(Phase::Reported).unwrap();
        state.approve(approval()).unwrap();
        state.advance(Phase::Publishing).unwrap();
        state
    }

    #[test]
    fn a_new_release_starts_with_nothing_published_and_an_rc_tag() {
        let state = fresh();
        assert_eq!(state.phase, Phase::Started);
        assert_eq!(state.rc_tag, "v0.1.0-rc.1");
        assert_eq!(state.remaining(), vec!["nanna", "nanna-effects"]);
        assert!(state.approval.is_none());
    }

    #[test]
    fn start_rejects_commits_that_are_not_full_lowercase_hex() {
        for bad in [
            "",
            "abc",
            &COMMIT.to_uppercase(),
            &COMMIT[..39],
            "g".repeat(40).as_str(),
        ] {
            let error =
                State::start(Version::new(0, 1, 0), ReleaseKind::Minor, bad, &[]).unwrap_err();
            assert!(matches!(error, StateError::BadCommit(_)), "{bad:?}");
            assert!(error.to_string().contains("40 character"));
        }
    }

    #[test]
    fn phases_advance_one_step_at_a_time() {
        let mut state = fresh();
        assert!(matches!(
            state.advance(Phase::Reported),
            Err(StateError::BadTransition { .. })
        ));
        state.advance(Phase::Benched).unwrap();
        state.advance(Phase::Reported).unwrap();
        assert_eq!(state.phase, Phase::Reported);
    }

    #[test]
    fn approval_and_completion_have_their_own_guarded_paths() {
        let mut state = fresh();
        state.advance(Phase::Benched).unwrap();
        state.advance(Phase::Reported).unwrap();
        assert!(state.advance(Phase::Approved).is_err());
        let mut publishing = at_publishing();
        assert!(publishing.advance(Phase::Published).is_err());
    }

    #[test]
    fn approval_needs_the_reported_phase() {
        let mut state = fresh();
        let error = state.approve(approval()).unwrap_err();
        assert!(error.to_string().contains("Started"));
    }

    #[test]
    fn approval_must_carry_a_real_digest_and_the_rc_commit() {
        let mut state = fresh();
        state.advance(Phase::Benched).unwrap();
        state.advance(Phase::Reported).unwrap();
        let mut bad_digest = approval();
        bad_digest.release_md_sha256 = "abc".to_string();
        assert!(matches!(
            state.approve(bad_digest),
            Err(StateError::BadDigest(_))
        ));
        let mut other_commit = approval();
        other_commit.rc_commit = "f".repeat(40);
        let error = state.approve(other_commit).unwrap_err();
        assert!(error.to_string().contains(&"f".repeat(40)));
        assert_eq!(state.phase, Phase::Reported);
        assert!(state.approval.is_none());
        state.approve(approval()).unwrap();
        assert_eq!(state.phase, Phase::Approved);
        assert_eq!(state.approval, Some(approval()));
    }

    #[test]
    fn crates_are_only_marked_while_publishing_and_only_known_ones() {
        let mut early = fresh();
        assert!(matches!(
            early.mark_published("nanna"),
            Err(StateError::NotPublishing(Phase::Started))
        ));
        let mut state = at_publishing();
        assert!(matches!(
            state.mark_published("other"),
            Err(StateError::UnknownCrate(_))
        ));
        state.mark_published("nanna-effects").unwrap();
        assert_eq!(state.remaining(), vec!["nanna"]);
    }

    #[test]
    fn finishing_needs_every_crate_published() {
        let mut state = at_publishing();
        state.mark_published("nanna-effects").unwrap();
        let error = state.finish().unwrap_err();
        assert!(error.to_string().contains("nanna"));
        assert_eq!(state.phase, Phase::Publishing);
        state.mark_published("nanna").unwrap();
        state.finish().unwrap();
        assert_eq!(state.phase, Phase::Published);
        assert!(state.remaining().is_empty());
    }

    #[test]
    fn finishing_before_publishing_is_a_bad_transition() {
        assert!(matches!(
            fresh().finish(),
            Err(StateError::BadTransition { .. })
        ));
    }

    #[test]
    fn every_phase_has_a_hint_and_only_published_has_no_next() {
        let mut phase = Phase::Started;
        let mut seen = 1;
        assert!(!phase.hint().is_empty());
        while let Some(next) = phase.next() {
            assert!(!next.hint().is_empty());
            phase = next;
            seen += 1;
        }
        assert_eq!((phase, seen), (Phase::Published, 6));
    }

    #[test]
    fn state_round_trips_through_its_file_and_resumes_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_path(dir.path(), Version::new(0, 1, 0));
        assert!(path.ends_with("releases/0.1.0/state.toml"));
        let mut state = at_publishing();
        state.mark_published("nanna-effects").unwrap();
        state.save(&path).unwrap();
        let loaded = State::load(&path).unwrap();
        assert_eq!(loaded, state);
        assert_eq!(loaded.remaining(), vec!["nanna"]);
    }

    #[test]
    fn loading_reports_missing_and_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("none.toml");
        assert!(matches!(State::load(&missing), Err(StateError::Io { .. })));
        let broken = dir.path().join("broken.toml");
        fs::write(&broken, "version = \"1.2\"\n").unwrap();
        let error = State::load(&broken).unwrap_err();
        assert!(matches!(error, StateError::Parse { .. }));
        assert!(error.to_string().contains("broken.toml"));
    }

    #[test]
    fn saving_into_an_unwritable_place_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        fs::write(&blocker, "").unwrap();
        let error = fresh().save(&blocker.join("state.toml")).unwrap_err();
        assert!(matches!(error, StateError::Io { .. }));
    }

    proptest! {
        #[test]
        fn any_published_subset_survives_a_save_and_load(done in proptest::collection::vec(any::<bool>(), 2)) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.toml");
            let mut state = at_publishing();
            for (name, flag) in ["nanna", "nanna-effects"].iter().zip(&done) {
                if *flag {
                    state.mark_published(name).unwrap();
                }
            }
            state.save(&path).unwrap();
            prop_assert_eq!(State::load(&path).unwrap(), state);
        }
    }
}
