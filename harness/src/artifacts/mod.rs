use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub mod access;
pub mod admin;
pub mod audit;
pub mod gate;
mod patch;
pub mod probes;
pub mod review;
mod summary;

pub use gate::{artifacts_of, client_error, client_view, gate, Gate, WITHHELD_TEXT};
pub(crate) use patch::capture;
#[cfg(test)]
pub(crate) use patch::tests as patch_tests;
pub use summary::{
    bounded, AuditSummary, ByteRange, Coverage, FindingRow, ProbeOutcome, ProbeRow, TokenUse,
    MAX_CODE_CHARS, MAX_FINDINGS, MAX_PATH_CHARS, MAX_PROBE_ROWS,
};

pub const PATCH_ID: &str = "patch";
pub const PATCH_KIND: &str = "patch";
pub const PATCH_MEDIA_TYPE: &str = "text/x-diff";
pub const PATCH_FORMAT: &str = "git diff --binary --full-index";
pub const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_REASONS: usize = 10;
pub const MAX_REASON_CHARS: usize = 200;
pub const MAX_AUDITOR_CHARS: usize = 128;
pub const HUMAN_IDENTITY: &str = "human";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Stored,
    Withheld,
    ArtifactTooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactState {
    Quarantined,
    Escalated,
    Released,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Escalated,
    Released,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Auditor {
    pub identity: String,
    pub probe_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub decision: Decision,
    pub sha256: String,
    pub auditor: Auditor,
    pub reasons: Vec<String>,
    pub decided_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    Quarantined,
    Escalated,
    Rejected,
    Withheld,
    TooLarge,
    Missing,
    Expired,
}

impl Blocked {
    pub fn code(self) -> &'static str {
        match self {
            Blocked::Quarantined => "quarantined",
            Blocked::Escalated => "escalated",
            Blocked::Rejected => "rejected",
            Blocked::Withheld => "withheld",
            Blocked::TooLarge => "too_large",
            Blocked::Missing => "missing",
            Blocked::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    #[error("no such artifact")]
    NotFound,
    #[error("the artifact holds no bytes, so no verdict can apply to it")]
    NotStored,
    #[error("the verdict is bound to a different sha256 than the artifact")]
    HashMismatch,
    #[error("the artifact is already {0:?}, which is final")]
    Final(ArtifactState),
    #[error("an escalated artifact is released only by a human")]
    EscalationNeedsHuman,
    #[error("a release needs a coverage record that spans every byte of the artifact")]
    CoverageIncomplete,
    #[error("only an escalated artifact can be released by a human, so the audit runs first")]
    NotEscalated,
    #[error("invalid verdict: {0}")]
    InvalidVerdict(&'static str),
    #[error("the verdict was not written to disk: {0}")]
    NotDurable(String),
}

#[derive(Clone, PartialEq, Eq)]
struct Bytes(Arc<Vec<u8>>);

impl std::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Artifact {
    id: String,
    kind: String,
    media_type: String,
    status: Availability,
    size: Option<u64>,
    sha256: Option<String>,
    created_at: DateTime<Utc>,
    verdict: Option<Verdict>,
    prior: Option<Verdict>,
    meta: Value,
    bytes: Option<Bytes>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Manifest {
    pub id: String,
    pub kind: String,
    pub media_type: String,
    pub status: Availability,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub state: ArtifactState,
    pub verdict: Option<Verdict>,
    pub meta: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ArtifactRecord {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) media_type: String,
    pub(crate) status: Availability,
    pub(crate) size: Option<u64>,
    pub(crate) sha256: Option<String>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) verdict: Option<Verdict>,
    #[serde(default)]
    pub(crate) prior: Option<Verdict>,
    pub(crate) meta: Value,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Artifact {
    fn empty(status: Availability, meta: Value) -> Self {
        Self {
            id: PATCH_ID.to_string(),
            kind: PATCH_KIND.to_string(),
            media_type: PATCH_MEDIA_TYPE.to_string(),
            status,
            size: None,
            sha256: None,
            created_at: Utc::now(),
            verdict: None,
            prior: None,
            meta,
            bytes: None,
        }
    }

    pub(crate) fn dated(mut self, created_at: DateTime<Utc>) -> Self {
        self.created_at = created_at;
        self
    }

    pub fn patch(bytes: Vec<u8>, meta: Value) -> Self {
        Self {
            size: Some(bytes.len() as u64),
            sha256: Some(sha256_hex(&bytes)),
            bytes: Some(Bytes(Arc::new(bytes))),
            ..Self::empty(Availability::Stored, meta)
        }
    }

    pub fn withheld(meta: Value) -> Self {
        Self::empty(Availability::Withheld, meta)
    }

    pub fn too_large(size: u64, meta: Value) -> Self {
        Self {
            size: Some(size),
            ..Self::empty(Availability::ArtifactTooLarge, meta)
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn status(&self) -> Availability {
        self.status
    }

    pub fn size(&self) -> Option<u64> {
        self.size
    }

    pub fn sha256(&self) -> Option<&str> {
        self.sha256.as_deref()
    }

    pub fn meta(&self) -> &Value {
        &self.meta
    }

    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }

    pub fn state(&self) -> ArtifactState {
        match self.verdict.as_ref().map(|verdict| verdict.decision) {
            None => ArtifactState::Quarantined,
            Some(Decision::Escalated) => ArtifactState::Escalated,
            Some(Decision::Released) => ArtifactState::Released,
            Some(Decision::Rejected) => ArtifactState::Rejected,
        }
    }

    pub fn blocked(&self) -> Option<Blocked> {
        match (self.status, self.state()) {
            (Availability::Withheld, _) => Some(Blocked::Withheld),
            (Availability::ArtifactTooLarge, _) => Some(Blocked::TooLarge),
            (Availability::Stored, ArtifactState::Quarantined) => Some(Blocked::Quarantined),
            (Availability::Stored, ArtifactState::Escalated) => Some(Blocked::Escalated),
            (Availability::Stored, ArtifactState::Rejected) => Some(Blocked::Rejected),
            (Availability::Stored, ArtifactState::Released) => None,
        }
    }

    pub fn released_bytes(&self) -> Result<&[u8], Blocked> {
        match self.blocked() {
            Some(blocked) => Err(blocked),
            None => self.bytes_for_audit().ok_or(Blocked::Missing),
        }
    }

    pub fn bytes_for_audit(&self) -> Option<&[u8]> {
        self.bytes.as_ref().map(|bytes| bytes.0.as_slice())
    }

    pub fn apply(&mut self, verdict: Verdict) -> Result<(), ReleaseError> {
        let Some(sha256) = &self.sha256 else {
            return Err(ReleaseError::NotStored);
        };
        if *sha256 != verdict.sha256 {
            return Err(ReleaseError::HashMismatch);
        }
        validate(&verdict)?;
        if verdict.decision == Decision::Released && !self.fully_covered_by(&verdict) {
            return Err(ReleaseError::CoverageIncomplete);
        }
        match (self.state(), verdict.decision) {
            (ArtifactState::Quarantined, _) | (ArtifactState::Escalated, Decision::Rejected) => {
                self.verdict = Some(verdict);
                Ok(())
            }
            (ArtifactState::Escalated, Decision::Released) => {
                Err(ReleaseError::EscalationNeedsHuman)
            }
            (state, _) => Err(ReleaseError::Final(state)),
        }
    }

    fn fully_covered_by(&self, verdict: &Verdict) -> bool {
        match (&verdict.coverage, &self.sha256, self.size) {
            (Some(coverage), Some(sha256), Some(size)) => coverage.complete_for(sha256, size),
            _ => false,
        }
    }

    pub fn prior_verdict(&self) -> Option<&Verdict> {
        self.prior.as_ref()
    }

    pub fn apply_human(
        &mut self,
        _authority: &admin::HumanAuthority,
        decision: Decision,
        reason: &str,
    ) -> Result<Verdict, ReleaseError> {
        let Some(sha256) = self.sha256.clone() else {
            return Err(ReleaseError::NotStored);
        };
        if decision == Decision::Escalated {
            return Err(ReleaseError::InvalidVerdict("decision"));
        }
        let state = self.state();
        match (state, decision) {
            (ArtifactState::Released | ArtifactState::Rejected, _) => {
                return Err(ReleaseError::Final(state))
            }
            (ArtifactState::Quarantined, Decision::Released) => {
                return Err(ReleaseError::NotEscalated)
            }
            _ => {}
        }
        let before = self.verdict.as_ref();
        let verdict = Verdict {
            decision,
            sha256,
            auditor: Auditor {
                identity: HUMAN_IDENTITY.to_string(),
                probe_version: before
                    .map(|v| v.auditor.probe_version.clone())
                    .unwrap_or_else(|| HUMAN_IDENTITY.to_string()),
            },
            reasons: vec![reason.to_string()],
            decided_at: Utc::now(),
            coverage: before.and_then(|v| v.coverage.clone()),
            audit: before.and_then(|v| v.audit.clone()),
        };
        self.adopt_human(verdict.clone())?;
        Ok(verdict)
    }

    fn adopt_human(&mut self, verdict: Verdict) -> Result<(), ReleaseError> {
        if self.sha256.as_deref() != Some(verdict.sha256.as_str()) {
            return Err(ReleaseError::HashMismatch);
        }
        validate(&verdict)?;
        match self.state() {
            ArtifactState::Escalated => {}
            ArtifactState::Quarantined if verdict.decision == Decision::Rejected => {}
            ArtifactState::Quarantined => return Err(ReleaseError::NotEscalated),
            state => return Err(ReleaseError::Final(state)),
        }
        self.prior = self.verdict.take();
        self.verdict = Some(verdict);
        Ok(())
    }

    pub fn manifest(&self, expires_at: Option<DateTime<Utc>>) -> Manifest {
        Manifest {
            id: self.id.clone(),
            kind: self.kind.clone(),
            media_type: self.media_type.clone(),
            status: self.status,
            size: self.size,
            sha256: self.sha256.clone(),
            created_at: self.created_at,
            expires_at,
            state: self.state(),
            verdict: self.verdict.clone(),
            meta: self.meta.clone(),
        }
    }

    pub(crate) fn record(&self) -> ArtifactRecord {
        ArtifactRecord {
            id: self.id.clone(),
            kind: self.kind.clone(),
            media_type: self.media_type.clone(),
            status: self.status,
            size: self.size,
            sha256: self.sha256.clone(),
            created_at: self.created_at,
            verdict: self.verdict.clone(),
            prior: self.prior.clone(),
            meta: self.meta.clone(),
        }
    }

    pub(crate) fn restore(record: ArtifactRecord, bytes: Option<Vec<u8>>) -> Option<Self> {
        let bytes = match record.status {
            Availability::Stored => {
                let bytes = bytes?;
                if record.size != Some(bytes.len() as u64)
                    || record.sha256.as_deref() != Some(sha256_hex(&bytes).as_str())
                {
                    return None;
                }
                Some(Bytes(Arc::new(bytes)))
            }
            Availability::Withheld | Availability::ArtifactTooLarge => None,
        };
        let mut artifact = Self {
            id: record.id,
            kind: record.kind,
            media_type: record.media_type,
            status: record.status,
            size: record.size,
            sha256: record.sha256.filter(|_| bytes.is_some()),
            created_at: record.created_at,
            verdict: None,
            prior: None,
            meta: record.meta,
            bytes,
        };
        match (record.prior, record.verdict) {
            (Some(prior), Some(decided)) => {
                let _ = artifact.apply(prior);
                let _ = artifact.adopt_human(decided);
            }
            (None, Some(verdict)) => {
                let _ = artifact.apply(verdict);
            }
            (Some(prior), None) => {
                let _ = artifact.apply(prior);
            }
            (None, None) => {}
        }
        Some(artifact)
    }
}

fn printable(text: &str, max: usize) -> bool {
    text.chars().count() <= max && !text.chars().any(char::is_control)
}

fn validate(verdict: &Verdict) -> Result<(), ReleaseError> {
    let named = |text: &str| !text.is_empty() && printable(text, MAX_AUDITOR_CHARS);
    if !named(&verdict.auditor.identity) {
        return Err(ReleaseError::InvalidVerdict("auditor identity"));
    }
    if !named(&verdict.auditor.probe_version) {
        return Err(ReleaseError::InvalidVerdict("probe version"));
    }
    if verdict.reasons.len() > MAX_REASONS
        || !verdict
            .reasons
            .iter()
            .all(|reason| printable(reason, MAX_REASON_CHARS))
    {
        return Err(ReleaseError::InvalidVerdict("reasons"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn verdict_for(artifact: &Artifact, decision: Decision) -> Verdict {
        Verdict {
            decision,
            sha256: artifact.sha256().unwrap().to_string(),
            auditor: Auditor {
                identity: "artifact-auditor".to_string(),
                probe_version: "1".to_string(),
            },
            reasons: vec!["checked".to_string()],
            decided_at: Utc::now(),
            coverage: Some(Coverage {
                sha256: artifact.sha256().unwrap().to_string(),
                size: artifact.size().unwrap(),
                ranges: vec![ByteRange {
                    start: 0,
                    end: artifact.size().unwrap(),
                }],
                chunk_errors: 0,
            }),
            audit: None,
        }
    }

    fn patch() -> Artifact {
        Artifact::patch(b"diff --git a/a b/a\n".to_vec(), json!({"base_ref": "abc"}))
    }

    #[test]
    fn sha256_matches_the_published_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_new_artifact_is_quarantined_and_serves_nothing() {
        let artifact = patch();
        assert_eq!(artifact.state(), ArtifactState::Quarantined);
        assert_eq!(artifact.released_bytes(), Err(Blocked::Quarantined));
        assert_eq!(artifact.size(), Some(19));
        assert_eq!(
            artifact.sha256(),
            Some(sha256_hex(b"diff --git a/a b/a\n").as_str())
        );
        assert_eq!(artifact.bytes_for_audit().map(<[u8]>::len), Some(19));
    }

    #[test]
    fn a_release_verdict_bound_to_the_hash_releases_the_bytes() {
        let mut artifact = patch();
        let verdict = verdict_for(&artifact, Decision::Released);
        artifact.apply(verdict.clone()).unwrap();
        assert_eq!(artifact.state(), ArtifactState::Released);
        assert_eq!(artifact.verdict(), Some(&verdict));
        assert_eq!(artifact.blocked(), None);
        assert_eq!(artifact.released_bytes().unwrap(), b"diff --git a/a b/a\n");
    }

    #[test]
    fn a_verdict_for_another_hash_is_refused() {
        let mut artifact = patch();
        let other = Artifact::patch(b"different".to_vec(), json!({}));
        let verdict = verdict_for(&other, Decision::Released);
        assert_eq!(artifact.apply(verdict), Err(ReleaseError::HashMismatch));
        assert_eq!(artifact.state(), ArtifactState::Quarantined);
    }

    #[test]
    fn a_verdict_needs_a_named_auditor_a_probe_version_and_bounded_reasons() {
        type Spoil = fn(&mut Verdict);
        let spoils: [Spoil; 7] = [
            |v| v.auditor.identity.clear(),
            |v| v.auditor.probe_version.clear(),
            |v| v.auditor.identity = "x".repeat(MAX_AUDITOR_CHARS + 1),
            |v| v.auditor.probe_version = "a\nb".to_string(),
            |v| v.reasons = vec!["r".to_string(); MAX_REASONS + 1],
            |v| v.reasons = vec!["r".repeat(MAX_REASON_CHARS + 1)],
            |v| v.reasons = vec!["line\nbreak".to_string()],
        ];
        for spoil in spoils {
            let mut artifact = patch();
            let mut verdict = verdict_for(&artifact, Decision::Released);
            spoil(&mut verdict);
            assert!(matches!(
                artifact.apply(verdict),
                Err(ReleaseError::InvalidVerdict(_))
            ));
            assert_eq!(artifact.state(), ArtifactState::Quarantined);
        }
    }

    #[test]
    fn a_release_without_a_complete_coverage_record_is_refused() {
        let spoils: [fn(&mut Verdict); 6] = [
            |v| v.coverage = None,
            |v| v.coverage.as_mut().unwrap().ranges.clear(),
            |v| v.coverage.as_mut().unwrap().ranges[0].end -= 1,
            |v| v.coverage.as_mut().unwrap().chunk_errors = 1,
            |v| v.coverage.as_mut().unwrap().sha256 = sha256_hex(b"other"),
            |v| v.coverage.as_mut().unwrap().size += 1,
        ];
        for spoil in spoils {
            let mut artifact = patch();
            let mut verdict = verdict_for(&artifact, Decision::Released);
            spoil(&mut verdict);
            assert_eq!(
                artifact.apply(verdict),
                Err(ReleaseError::CoverageIncomplete)
            );
            assert_eq!(artifact.state(), ArtifactState::Quarantined);
        }
    }

    #[test]
    fn escalating_and_rejecting_need_no_coverage() {
        for decision in [Decision::Escalated, Decision::Rejected] {
            let mut artifact = patch();
            let mut verdict = verdict_for(&artifact, decision);
            verdict.coverage = None;
            artifact.apply(verdict).unwrap();
        }
    }

    #[test]
    fn a_human_releases_only_an_escalated_artifact_and_the_record_survives_a_restart() {
        let authority = admin::test_authority();
        let mut quarantined = patch();
        assert_eq!(
            quarantined.apply_human(&authority, Decision::Released, "ok"),
            Err(ReleaseError::NotEscalated)
        );
        assert_eq!(
            quarantined.apply_human(&authority, Decision::Escalated, "ok"),
            Err(ReleaseError::InvalidVerdict("decision"))
        );

        let mut artifact = patch();
        let mut escalation = verdict_for(&artifact, Decision::Escalated);
        escalation.audit = Some(AuditSummary {
            started_at: Utc::now(),
            wall_ms: 5,
            model: "m".into(),
            tokens: TokenUse::default(),
            chunks: 1,
            probes: vec![],
            findings: vec![],
            escalation_reason: Some("secrets".into()),
        });
        artifact.apply(escalation.clone()).unwrap();
        let released = artifact
            .apply_human(&authority, Decision::Released, "reviewed by hand")
            .unwrap();
        assert_eq!(released.auditor.identity, HUMAN_IDENTITY);
        assert_eq!(released.auditor.probe_version, "1");
        assert_eq!(released.reasons, ["reviewed by hand"]);
        assert_eq!(released.audit, escalation.audit);
        assert_eq!(artifact.state(), ArtifactState::Released);
        assert_eq!(artifact.prior_verdict(), Some(&escalation));
        assert_eq!(artifact.released_bytes().unwrap(), b"diff --git a/a b/a\n");

        let bytes = artifact.bytes_for_audit().unwrap().to_vec();
        let restored = Artifact::restore(artifact.record(), Some(bytes.clone())).unwrap();
        assert_eq!(restored, artifact);

        let mut forged = artifact.record();
        forged.prior = None;
        let restored = Artifact::restore(forged, Some(bytes)).unwrap();
        assert_eq!(restored.state(), ArtifactState::Released);
    }

    #[test]
    fn a_human_can_reject_from_either_open_state_and_nothing_reopens_a_final_one() {
        let authority = admin::test_authority();
        let mut quarantined = patch();
        let rejected = quarantined
            .apply_human(&authority, Decision::Rejected, "no")
            .unwrap();
        assert_eq!(rejected.auditor.probe_version, HUMAN_IDENTITY);
        assert_eq!(quarantined.state(), ArtifactState::Rejected);
        assert_eq!(quarantined.prior_verdict(), None);
        for decision in [Decision::Released, Decision::Rejected] {
            assert_eq!(
                quarantined.apply_human(&authority, decision, "again"),
                Err(ReleaseError::Final(ArtifactState::Rejected))
            );
        }

        let mut escalated = patch();
        escalated
            .apply(verdict_for(&escalated, Decision::Escalated))
            .unwrap();
        escalated
            .apply_human(&authority, Decision::Rejected, "no")
            .unwrap();
        assert_eq!(escalated.state(), ArtifactState::Rejected);

        let mut released = patch();
        released
            .apply(verdict_for(&released, Decision::Released))
            .unwrap();
        assert_eq!(
            released.apply_human(&authority, Decision::Rejected, "late"),
            Err(ReleaseError::Final(ArtifactState::Released))
        );
    }

    #[test]
    fn a_human_decision_needs_stored_bytes_and_a_printable_reason() {
        let authority = admin::test_authority();
        let mut withheld = Artifact::withheld(json!({}));
        assert_eq!(
            withheld.apply_human(&authority, Decision::Rejected, "x"),
            Err(ReleaseError::NotStored)
        );
        let mut artifact = patch();
        for reason in ["line\nbreak".to_string(), "r".repeat(MAX_REASON_CHARS + 1)] {
            assert_eq!(
                artifact.apply_human(&authority, Decision::Rejected, &reason),
                Err(ReleaseError::InvalidVerdict("reasons"))
            );
            assert_eq!(artifact.state(), ArtifactState::Quarantined);
        }
    }

    #[test]
    fn a_stored_human_record_cannot_be_adopted_over_other_bytes_or_states() {
        let mut artifact = patch();
        let mut other = Artifact::patch(b"different".to_vec(), json!({}));
        other
            .apply(verdict_for(&other, Decision::Escalated))
            .unwrap();
        let foreign = other.verdict().unwrap().clone();
        assert_eq!(
            artifact.adopt_human(foreign),
            Err(ReleaseError::HashMismatch)
        );
        let release = verdict_for(&artifact, Decision::Released);
        assert_eq!(
            artifact.adopt_human(release.clone()),
            Err(ReleaseError::NotEscalated)
        );
        artifact.apply(release.clone()).unwrap();
        assert_eq!(
            artifact.adopt_human(release),
            Err(ReleaseError::Final(ArtifactState::Released))
        );
    }

    #[test]
    fn a_record_without_the_new_fields_still_loads() {
        let artifact = patch();
        let mut value = serde_json::to_value(artifact.record()).unwrap();
        value.as_object_mut().unwrap().remove("prior");
        let record: ArtifactRecord = serde_json::from_value(value).unwrap();
        let bytes = artifact.bytes_for_audit().unwrap().to_vec();
        assert_eq!(Artifact::restore(record, Some(bytes)).unwrap(), artifact);
        let old = json!({"decision": "released", "sha256": "h", "auditor": {"identity": "a", "probe_version": "1"}, "reasons": [], "decided_at": "2026-12-01T00:00:00Z"});
        let verdict: Verdict = serde_json::from_value(old).unwrap();
        assert!(verdict.coverage.is_none() && verdict.audit.is_none());
    }

    #[test]
    fn rejected_and_released_are_final() {
        for (first, state) in [
            (Decision::Released, ArtifactState::Released),
            (Decision::Rejected, ArtifactState::Rejected),
        ] {
            for second in [Decision::Released, Decision::Rejected, Decision::Escalated] {
                let mut artifact = patch();
                artifact.apply(verdict_for(&artifact, first)).unwrap();
                let verdict = verdict_for(&artifact, second);
                assert_eq!(artifact.apply(verdict), Err(ReleaseError::Final(state)));
                assert_eq!(artifact.state(), state);
            }
        }
    }

    #[test]
    fn an_escalated_artifact_can_be_rejected_but_never_released_by_a_verdict() {
        let mut artifact = patch();
        artifact
            .apply(verdict_for(&artifact, Decision::Escalated))
            .unwrap();
        assert_eq!(artifact.released_bytes(), Err(Blocked::Escalated));
        let release = verdict_for(&artifact, Decision::Released);
        assert_eq!(
            artifact.apply(release),
            Err(ReleaseError::EscalationNeedsHuman)
        );
        let again = verdict_for(&artifact, Decision::Escalated);
        assert_eq!(
            artifact.apply(again),
            Err(ReleaseError::Final(ArtifactState::Escalated))
        );
        artifact
            .apply(verdict_for(&artifact, Decision::Rejected))
            .unwrap();
        assert_eq!(artifact.released_bytes(), Err(Blocked::Rejected));
    }

    #[test]
    fn withheld_and_oversize_artifacts_hold_no_bytes_and_accept_no_verdict() {
        let template = patch();
        for (mut artifact, status, blocked, size) in [
            (
                Artifact::withheld(json!({"reason": "protected_path"})),
                Availability::Withheld,
                Blocked::Withheld,
                None,
            ),
            (
                Artifact::too_large(70, json!({})),
                Availability::ArtifactTooLarge,
                Blocked::TooLarge,
                Some(70),
            ),
        ] {
            assert_eq!(artifact.status(), status);
            assert_eq!(artifact.size(), size);
            assert_eq!(artifact.sha256(), None);
            assert_eq!(artifact.bytes_for_audit(), None);
            assert_eq!(artifact.released_bytes(), Err(blocked));
            assert_eq!(
                artifact.apply(verdict_for(&template, Decision::Released)),
                Err(ReleaseError::NotStored)
            );
        }
    }

    #[test]
    fn the_manifest_has_the_agreed_fields_and_no_git_fields_at_the_top() {
        let artifact = patch();
        let expires = Utc::now();
        let value = serde_json::to_value(artifact.manifest(Some(expires))).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "created_at",
                "expires_at",
                "id",
                "kind",
                "media_type",
                "meta",
                "sha256",
                "size",
                "state",
                "status",
                "verdict"
            ]
        );
        assert_eq!(value["id"], "patch");
        assert_eq!(value["kind"], "patch");
        assert_eq!(value["media_type"], "text/x-diff");
        assert_eq!(value["status"], "stored");
        assert_eq!(value["state"], "quarantined");
        assert_eq!(value["verdict"], Value::Null);
        assert_eq!(value["meta"]["base_ref"], "abc");
        assert_eq!(
            serde_json::to_value(Availability::ArtifactTooLarge).unwrap(),
            "artifact_too_large"
        );
    }

    #[test]
    fn every_blocked_reason_has_its_own_code() {
        let codes: Vec<&str> = [
            Blocked::Quarantined,
            Blocked::Escalated,
            Blocked::Rejected,
            Blocked::Withheld,
            Blocked::TooLarge,
            Blocked::Missing,
            Blocked::Expired,
        ]
        .into_iter()
        .map(Blocked::code)
        .collect();
        assert_eq!(
            codes,
            [
                "quarantined",
                "escalated",
                "rejected",
                "withheld",
                "too_large",
                "missing",
                "expired"
            ]
        );
    }

    #[test]
    fn a_record_restores_with_its_verdict_only_over_the_same_bytes() {
        let mut artifact = patch();
        artifact
            .apply(verdict_for(&artifact, Decision::Released))
            .unwrap();
        let bytes = artifact.bytes_for_audit().unwrap().to_vec();
        let restored = Artifact::restore(artifact.record(), Some(bytes.clone())).unwrap();
        assert_eq!(restored, artifact);
        let mut swapped = bytes.clone();
        swapped[0] ^= 1;
        assert!(Artifact::restore(artifact.record(), Some(swapped)).is_none());
        assert!(Artifact::restore(artifact.record(), Some(bytes[1..].to_vec())).is_none());
        assert!(Artifact::restore(artifact.record(), None).is_none());
        let mut forged = artifact.record();
        forged.verdict.as_mut().unwrap().sha256 = sha256_hex(b"other");
        let restored = Artifact::restore(forged, Some(bytes)).unwrap();
        assert_eq!(restored.state(), ArtifactState::Quarantined);
    }

    #[test]
    fn a_record_holding_only_a_prior_verdict_restores_it_as_the_verdict() {
        let mut artifact = patch();
        artifact
            .apply(verdict_for(&artifact, Decision::Escalated))
            .unwrap();
        let mut record = artifact.record();
        record.prior = record.verdict.take();
        let bytes = artifact.bytes_for_audit().unwrap().to_vec();
        let restored = Artifact::restore(record, Some(bytes)).unwrap();
        assert_eq!(restored.state(), ArtifactState::Escalated);
    }

    #[test]
    fn a_record_without_bytes_restores_without_a_verdict() {
        let withheld = Artifact::withheld(json!({}));
        let mut record = withheld.record();
        record.verdict = Some(verdict_for(&patch(), Decision::Released));
        let restored = Artifact::restore(record, Some(vec![1])).unwrap();
        assert_eq!(restored, withheld);
        assert_eq!(restored.bytes_for_audit(), None);
    }

    #[test]
    fn debug_output_never_prints_the_bytes() {
        let shown = format!("{:?}", Artifact::patch(b"SECRETBYTES".to_vec(), json!({})));
        assert!(shown.contains("11 bytes"), "{shown}");
        assert!(!shown.contains("SECRETBYTES"), "{shown}");
        assert!(!shown.contains("83, 69, 67"), "{shown}");
    }
}
