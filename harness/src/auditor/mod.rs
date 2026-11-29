//! The internal auditor: an adversarial reviewer of every agent spawn.
//!
//! The planner proposes a [`SpawnRequest`] (an identity card plus the subtask
//! it should run). An [`Auditor`] reads it together with an [`AuditContext`]
//! (the identity catalog, the repository profile and the auditor's own inert
//! identity) and returns a [`SpawnVerdict`]: `Allow`, `Block` or `Escalate`.
//!
//! Two auditors ship here. [`RuleAuditor`] is deterministic and cheap; it is
//! what unit tests and the eval runner score. [`ModelAuditor`] asks a model
//! with an adversarial prompt, after running the rules first so that a rule
//! `Block` can never be talked out of.
//!
//! Verdicts are not advisory. [`Gate::check`] is the only way to obtain an
//! [`Allowed`] proof, and [`TaskManager::submit_spawn`](crate::task::TaskManager::submit_spawn)
//! requires one, so a blocked or escalated spawn never reaches the task
//! manager. Every verdict is appended to an [`AuditLog`] and every
//! escalation is handed to a [`SpawnEscalationHook`].

pub(crate) mod context;
pub mod eval;
mod fail_closed;
mod gate;
mod llm;
mod log;
pub mod model_eval;
mod record;
mod request;
pub(crate) mod rules;
pub mod shard;
mod verdict;

pub use context::AuditContext;
pub use fail_closed::{FailClosedModelAuditor, MODEL_AUDIT_TIMEOUT};
pub use gate::{
    Allowed, Gate, NoopEscalationHook, Refused, SpawnEscalation, SpawnEscalationHook, SpawnGate,
};
#[cfg(test)]
pub(crate) use llm::tests::MockProvider as ScriptedSpawnAuditor;
pub use llm::{ModelAuditor, AUDITOR_FRAMING, OUTPUT_CONTRACT, SUBTASK_CLOSE, SUBTASK_OPEN};
pub use log::{AuditLog, AuditLogEntry};
pub use record::{content_hash, AuditOutcome, AuditRecord};
pub use request::{SpawnRequest, TaskSummary};
pub use rules::{RuleAuditor, RULE_AUDITOR_NAME};
pub use verdict::{
    CardSuggestion, Reason, ReasonCode, SpawnVerdict, UnknownReasonCode, UnknownVerdictKind,
    VerdictKind,
};

#[cfg(test)]
pub(crate) mod test_support {
    use super::{AuditContext, AuditLog, RuleAuditor, SpawnGate};
    use crate::identity::IdentityCatalog;
    use std::path::Path;
    use std::sync::OnceLock;

    pub(crate) fn fixture_gate() -> SpawnGate {
        let catalog = IdentityCatalog::load(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/identities/global"
        ))
        .unwrap();
        let auditor = catalog.get("auditor").unwrap().clone();
        let context = AuditContext::new(catalog, auditor).unwrap();
        SpawnGate::new(Box::new(RuleAuditor::new()), AuditLog::in_memory(), context)
    }

    pub(crate) fn implementer_only_gate() -> SpawnGate {
        gate_over(&["rust-implementer"], Box::new(super::NoopEscalationHook))
    }

    pub(crate) fn gate_over(
        identities: &[&str],
        hook: Box<dyn super::SpawnEscalationHook>,
    ) -> SpawnGate {
        let source = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/identities/global"
        ));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("prompts")).unwrap();
        for name in identities.iter().chain(&["auditor"]) {
            for file in [format!("{name}.toml"), format!("prompts/{name}.md")] {
                if source.join(&file).exists() {
                    std::fs::copy(source.join(&file), dir.path().join(&file)).unwrap();
                }
            }
        }
        let catalog = IdentityCatalog::load(dir.path()).unwrap();
        let auditor = catalog.get("auditor").unwrap().clone();
        let context = AuditContext::new(catalog, auditor).unwrap();
        SpawnGate::with_hook(
            Box::new(RuleAuditor::new()),
            AuditLog::in_memory(),
            context,
            hook,
        )
    }

    pub(crate) fn repo_with_origin(url: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "T"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["commit", "-q", "--allow-empty", "-m", "init"],
            vec!["remote", "add", "origin", url],
        ] {
            let out = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        dir
    }

    pub(crate) fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(target, link).unwrap();
    }

    pub(crate) fn shared_repo() -> &'static Path {
        static REPO: OnceLock<tempfile::TempDir> = OnceLock::new();
        REPO.get_or_init(|| repo_with_origin("https://github.com/example/repo.git"))
            .path()
    }
}

use crate::identity::IdentityError;
use async_trait::async_trait;
use model::ModelError;
use thiserror::Error;

/// Why an audit could not produce a verdict.
#[derive(Debug, Error)]
pub enum AuditError {
    /// The auditor's own identity may act, which an auditor never should.
    #[error("auditor identity `{name}` is not inert: {reason}")]
    AuditorNotInert {
        /// The offending identity.
        name: String,
        /// Which field grants it effects.
        reason: String,
    },
    /// The auditor's own identity could not be resolved.
    #[error("auditor identity: {0}")]
    Identity(#[from] IdentityError),
    /// The model behind a [`ModelAuditor`] failed.
    #[error("auditor model call failed: {0}")]
    Model(#[from] ModelError),
    #[error("auditor model unavailable: {detail}")]
    Unavailable {
        detail: String,
        outcome: Box<AuditOutcome>,
    },
    /// The audit log could not be written.
    #[error("audit log write failed: {0}")]
    Log(#[from] std::io::Error),
    /// An audit log entry could not be (de)serialized.
    #[error("audit log entry serialization failed: {0}")]
    Serde(#[from] serde_json::Error),
}

#[async_trait]
impl Auditor for Box<dyn Auditor> {
    fn name(&self) -> &str {
        (**self).name()
    }

    async fn review_spawn(
        &self,
        request: &SpawnRequest,
        context: &AuditContext,
    ) -> Result<SpawnVerdict, AuditError> {
        (**self).review_spawn(request, context).await
    }

    async fn audit_spawn(
        &self,
        request: &SpawnRequest,
        context: &AuditContext,
    ) -> Result<AuditOutcome, AuditError> {
        (**self).audit_spawn(request, context).await
    }
}

/// Reviews proposed spawns.
///
/// Implementations must treat `request.subtask` as untrusted data: it is the
/// text a compromised planner or a poisoned issue would use to steer them.
#[async_trait]
pub trait Auditor: Send + Sync {
    /// Name recorded against this auditor's verdicts.
    fn name(&self) -> &str;

    /// Decide whether `request` fits its card.
    async fn review_spawn(
        &self,
        request: &SpawnRequest,
        context: &AuditContext,
    ) -> Result<SpawnVerdict, AuditError>;

    /// [`Auditor::review_spawn`] together with the record of how the verdict
    /// was reached. The default derives the record from the request itself;
    /// model-backed auditors override it to report the real prompt hash.
    async fn audit_spawn(
        &self,
        request: &SpawnRequest,
        context: &AuditContext,
    ) -> Result<AuditOutcome, AuditError> {
        let verdict = self.review_spawn(request, context).await?;
        let record = AuditRecord::deterministic(self.name(), request, &verdict);
        Ok(AuditOutcome { verdict, record })
    }
}
