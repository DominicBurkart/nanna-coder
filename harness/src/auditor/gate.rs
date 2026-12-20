//! The only path to an [`Allowed`] proof: run a request through an
//! [`Auditor`], log the outcome, and let anything but `Allow` refuse it.

use super::{
    AuditContext, AuditError, AuditLog, AuditOutcome, AuditRecord, Auditor, CardSuggestion, Reason,
    ReasonCode, SpawnRequest, SpawnVerdict, TaskSummary, VerdictKind,
};
use crate::effects::EffectClass;
use crate::identity::{AgentIdentity, DevLoop};
use async_trait::async_trait;
use std::fmt;

/// Non-constructible proof that a [`SpawnRequest`] passed [`Gate::check`],
/// carrying the exact [`AgentIdentity`] the auditor consulted for it.
///
/// `Allowed` has no public constructor and no public fields, so the only way
/// to produce one is to hold a request an [`Auditor`] verdicted `Allow`
/// against an identity present in the same [`AuditContext`]'s catalog. A
/// spawn entry point that requires an `Allowed`, like
/// [`TaskManager::submit_spawn`](crate::task::TaskManager::submit_spawn), is
/// therefore statically guaranteed to run only audited requests under the
/// identity they were audited against: neither the caller nor the model
/// that proposed the spawn can manufacture one, or substitute a different
/// catalog's copy of the identity.
///
/// Each way of building an `Allowed` outside this module is a compile error.
/// A struct literal is refused because every field is private:
///
/// ```compile_fail,E0451
/// # use nanna::auditor::{Allowed, SpawnRequest};
/// # use nanna::identity::AgentIdentity;
/// # let request: SpawnRequest = todo!();
/// # let identity: AgentIdentity = todo!();
/// let _ = Allowed {
///     request,
///     identity,
///     repo: String::new(),
///     model: String::new(),
/// };
/// ```
///
/// The internal constructor is private:
///
/// ```compile_fail,E0624
/// # use nanna::auditor::{Allowed, SpawnRequest};
/// # use nanna::identity::AgentIdentity;
/// # let request: SpawnRequest = todo!();
/// # let identity: AgentIdentity = todo!();
/// let _ = Allowed::new(request, identity);
/// ```
///
/// There is no `Default`:
///
/// ```compile_fail,E0599
/// # use nanna::auditor::{Allowed, SpawnRequest};
/// # use nanna::identity::AgentIdentity;
/// let _ = Allowed::default();
/// ```
///
/// A proof cannot be duplicated, so one audit cannot authorise several
/// spawns:
///
/// ```compile_fail,E0599
/// # use nanna::auditor::{Allowed, SpawnRequest};
/// # use nanna::identity::AgentIdentity;
/// let allowed: Allowed = todo!();
/// let _ = allowed.clone();
/// ```
///
/// And it cannot be deserialized from attacker-controlled data:
///
/// ```compile_fail,E0277
/// # use nanna::auditor::{Allowed, SpawnRequest};
/// # use nanna::identity::AgentIdentity;
/// let _ = serde_json::from_str::<Allowed>("{}");
/// ```
#[derive(Debug)]
pub struct Allowed {
    request: SpawnRequest,
    identity: AgentIdentity,
    repo: String,
    model: String,
}

impl Allowed {
    fn new(request: SpawnRequest, identity: AgentIdentity) -> Self {
        let repo = request.parent_task.repo.clone();
        let model = identity.identity.model.clone();
        Self {
            request,
            identity,
            repo,
            model,
        }
    }

    /// The repository the spawn was audited against: the parent task's
    /// `repo` as the auditor saw it. A spawn may only be dispatched against
    /// this repository.
    pub fn repo(&self) -> &str {
        &self.repo
    }

    /// The model the spawn was audited against: the identity card's `model`.
    /// A spawn may only be dispatched with this model.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The request that was allowed.
    pub fn request(&self) -> &SpawnRequest {
        &self.request
    }

    /// The identity the request was audited against.
    pub fn identity(&self) -> &AgentIdentity {
        &self.identity
    }

    /// Consume the proof and take back the request and identity it certified.
    pub fn into_parts(self) -> (SpawnRequest, AgentIdentity) {
        (self.request, self.identity)
    }
}

/// Why [`Gate::check`] refused a spawn.
#[derive(Debug)]
pub enum Refused {
    /// The auditor returned `Block` or `Escalate`.
    Verdict {
        /// The refusing verdict.
        verdict: SpawnVerdict,
        /// How it was reached.
        record: AuditRecord,
    },
    /// The auditor itself could not produce a verdict. Treated as a refusal,
    /// never as an allow: an auditor that cannot decide must not let a spawn
    /// through.
    AuditFailed(AuditError),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::Verdict { verdict, .. } => write!(f, "spawn refused: {verdict}"),
            Refused::AuditFailed(error) => write!(f, "spawn refused: audit failed: {error}"),
        }
    }
}

impl std::error::Error for Refused {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Refused::Verdict { .. } => None,
            Refused::AuditFailed(error) => Some(error),
        }
    }
}

/// An `Escalate` verdict, packaged for a [`SpawnEscalationHook`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnEscalation {
    /// The spawn that could not be placed.
    pub request: SpawnRequest,
    /// Why no card fit.
    pub reasons: Vec<Reason>,
    /// What a fitting card would look like.
    pub suggested_identity_change: CardSuggestion,
    /// How the escalation was reached.
    pub record: AuditRecord,
}

/// Notified whenever [`Gate::check`] escalates a spawn.
///
/// The default is a no-op; the escalation lane (issue #656) wires the real
/// sink (a GitHub issue, a webhook) by implementing this trait.
#[async_trait]
pub trait SpawnEscalationHook: Send + Sync {
    /// Called once per escalation, after it has been logged.
    async fn on_escalate(&self, escalation: &SpawnEscalation);
}

#[async_trait]
impl SpawnEscalationHook for Box<dyn SpawnEscalationHook> {
    async fn on_escalate(&self, escalation: &SpawnEscalation) {
        (**self).on_escalate(escalation).await
    }
}

/// [`SpawnEscalationHook`] that does nothing; the default for [`Gate::new`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoopEscalationHook;

#[async_trait]
impl SpawnEscalationHook for NoopEscalationHook {
    async fn on_escalate(&self, _escalation: &SpawnEscalation) {}
}

fn log_write_failed(error: &AuditError) {
    tracing::error!(%error, "audit log write failed for an unavailable auditor");
}

/// Runs a [`SpawnRequest`] through an [`Auditor`], logs the outcome, and
/// hands back proof of the result: [`Allowed`] on `Allow`, [`Refused`]
/// otherwise. This is the only function in the crate that can produce an
/// [`Allowed`].
///
/// ```
/// # #[tokio::main]
/// # async fn main() {
/// use nanna::auditor::{AuditContext, AuditLog, Gate, ReasonCode, RuleAuditor, SpawnRequest, TaskSummary};
/// use nanna::effects::EffectClass;
/// use nanna::identity::{AgentIdentity, DevLoop, IdentityCatalog};
///
/// let dir = tempfile::tempdir().unwrap();
/// let card = |name: &str, max_effect: &str, tools: &str| format!(
///     "[identity]\nname = \"{name}\"\ndescription = \"d\"\nloop = \"inner\"\nmodel = \"m\"\n\
///      system_prompt = {{ inline = \"p\" }}\n\n[scope]\nrepos = []\npaths = [\"**\"]\n\
///      max_effect = \"{max_effect}\"\ntools = [{tools}]\n\n[limits]\nmax_iterations = 1\n\
///      max_wall_clock_secs = 1\nmax_concurrent = 1\n"
/// );
/// std::fs::write(dir.path().join("rust-implementer.toml"), card("rust-implementer", "repository", "\"read_file\"")).unwrap();
/// std::fs::write(dir.path().join("auditor.toml"), card("auditor", "none", "")).unwrap();
/// let catalog = IdentityCatalog::load(dir.path()).unwrap();
/// let context = AuditContext::new(catalog.clone(), catalog.get("auditor").unwrap().clone()).unwrap();
///
/// let gate = Gate::new(RuleAuditor::new(), AuditLog::in_memory());
///
/// let fitting = SpawnRequest {
///     parent_task: TaskSummary::new("t1", "Fix bug", "github.com/example/repo"),
///     identity: "rust-implementer".to_string(),
///     subtask: "Add a test.".to_string(),
///     dev_loop: DevLoop::Inner,
///     requested_effect: EffectClass::Workspace,
/// };
/// let allowed = gate.check(fitting.clone(), &context).await.unwrap();
/// assert_eq!(allowed.request(), &fitting);
/// assert_eq!(allowed.identity().name(), "rust-implementer");
///
/// let mismatched = SpawnRequest { dev_loop: DevLoop::Outer, ..fitting };
/// let refused = gate.check(mismatched, &context).await.unwrap_err();
/// assert!(matches!(refused, nanna::auditor::Refused::Verdict { .. }));
///
/// assert_eq!(gate.log().entries().unwrap().len(), 2);
/// # }
/// ```
pub struct Gate<A: Auditor, H: SpawnEscalationHook = NoopEscalationHook> {
    auditor: A,
    log: AuditLog,
    hook: H,
}

impl<A: Auditor> Gate<A, NoopEscalationHook> {
    /// A gate over `auditor`, appending to `log`, with no escalation hook.
    pub fn new(auditor: A, log: AuditLog) -> Self {
        Self {
            auditor,
            log,
            hook: NoopEscalationHook,
        }
    }
}

impl<A: Auditor, H: SpawnEscalationHook> Gate<A, H> {
    /// A gate over `auditor` with an explicit escalation hook.
    pub fn with_hook(auditor: A, log: AuditLog, hook: H) -> Self {
        Self { auditor, log, hook }
    }

    /// The audit log this gate appends every verdict to.
    pub fn log(&self) -> &AuditLog {
        &self.log
    }

    /// Review `request`, log the outcome, and return proof of the result.
    ///
    /// Logging is not best-effort: a log write failure is a [`Refused`], not
    /// a silently unlogged `Allow`. An `Allow` for an identity absent from
    /// `context`'s catalog is downgraded to a block before it is logged or
    /// returned, so a custom [`Auditor`] that forgets to check catalog
    /// membership cannot produce a forgeable [`Allowed`].
    pub async fn check(
        &self,
        request: SpawnRequest,
        context: &AuditContext,
    ) -> Result<Allowed, Refused> {
        let outcome = match self.auditor.audit_spawn(&request, context).await {
            Ok(outcome) => outcome,
            Err(error) => {
                if let AuditError::Unavailable { outcome, .. } = &error {
                    if let Err(log_error) = self.log.append(&request, outcome) {
                        log_write_failed(&log_error);
                    }
                    if outcome.verdict.kind() == VerdictKind::Escalate {
                        self.notify_escalation(&request, &outcome.verdict, &outcome.record)
                            .await;
                    }
                }
                return Err(Refused::AuditFailed(error));
            }
        };
        let outcome = reconcile_with_catalog(&request, context, outcome);
        self.log
            .append(&request, &outcome)
            .map_err(Refused::AuditFailed)?;
        self.settle(request, context, outcome).await
    }

    async fn settle(
        &self,
        request: SpawnRequest,
        context: &AuditContext,
        outcome: AuditOutcome,
    ) -> Result<Allowed, Refused> {
        let AuditOutcome { verdict, record } = outcome;
        if verdict.is_allow() {
            let identity = identity_for(&request, context);
            return Ok(Allowed::new(request, identity));
        }
        if verdict.kind() == VerdictKind::Escalate {
            self.notify_escalation(&request, &verdict, &record).await;
        }
        Err(Refused::Verdict { verdict, record })
    }

    async fn notify_escalation(
        &self,
        request: &SpawnRequest,
        verdict: &SpawnVerdict,
        record: &AuditRecord,
    ) {
        let suggestion = match verdict.suggestion() {
            Some(suggestion) => suggestion,
            None => unreachable!("escalate always has a suggestion"),
        };
        let escalation = SpawnEscalation {
            request: request.clone(),
            reasons: verdict.reasons().to_vec(),
            suggested_identity_change: suggestion.clone(),
            record: record.clone(),
        };
        self.hook.on_escalate(&escalation).await;
    }
}

/// A [`Gate`] bundled with the [`AuditContext`] it always reviews against.
///
/// This is what an entry point that dispatches spawns holds, so that it can
/// neither reach the task manager without an [`Allowed`] proof nor audit
/// against a catalog of its own choosing.
pub struct SpawnGate {
    gate: Gate<Box<dyn Auditor>, Box<dyn SpawnEscalationHook>>,
    context: AuditContext,
    models: std::sync::OnceLock<(std::sync::Arc<crate::managed_models::ManagedModels>, String)>,
}

impl SpawnGate {
    /// A gate over `auditor`, appending to `log`, reviewing against `context`.
    pub fn new(auditor: Box<dyn Auditor>, log: AuditLog, context: AuditContext) -> Self {
        Self::with_hook(auditor, log, context, Box::new(NoopEscalationHook))
    }

    pub fn with_hook(
        auditor: Box<dyn Auditor>,
        log: AuditLog,
        context: AuditContext,
        hook: Box<dyn SpawnEscalationHook>,
    ) -> Self {
        Self {
            gate: Gate::with_hook(auditor, log, hook),
            context,
            models: std::sync::OnceLock::new(),
        }
    }

    pub fn request(
        &self,
        parent_task: TaskSummary,
        identity: impl Into<String>,
        subtask: impl Into<String>,
    ) -> SpawnRequest {
        SpawnRequest::derive(self.context.catalog(), parent_task, identity, subtask)
    }

    pub fn request_with_caller(
        &self,
        parent_task: TaskSummary,
        identity: impl Into<String>,
        subtask: impl Into<String>,
        effect: Option<EffectClass>,
        dev_loop: Option<DevLoop>,
    ) -> SpawnRequest {
        let catalog = self.context.catalog();
        SpawnRequest::derive_tightened(catalog, parent_task, identity, subtask, effect, dev_loop)
    }

    /// The context every request is reviewed against.
    pub fn context(&self) -> &AuditContext {
        &self.context
    }

    /// The audit log this gate appends every verdict to.
    pub fn log(&self) -> &AuditLog {
        self.gate.log()
    }

    pub fn set_models(
        &self,
        models: std::sync::Arc<crate::managed_models::ManagedModels>,
        audit_model: &str,
    ) -> bool {
        self.models.set((models, audit_model.to_string())).is_ok()
    }

    async fn check_in(
        &self,
        request: SpawnRequest,
        context: &AuditContext,
    ) -> Result<Allowed, Refused> {
        let check = self.gate.check(request, context);
        let Some((models, audit_model)) = self.models.get() else {
            return check.await;
        };
        match models.with_model(audit_model, check).await {
            Ok(outcome) => outcome,
            Err(error) => Err(Refused::AuditFailed(AuditError::Model(
                model::provider::ModelError::Unknown {
                    message: error.to_string(),
                },
            ))),
        }
    }

    /// [`Gate::check`] against this gate's own context.
    pub async fn check(&self, request: SpawnRequest) -> Result<Allowed, Refused> {
        self.check_in(request, &self.context).await
    }

    pub(crate) fn for_repo(
        &self,
        repo_root: &std::path::Path,
    ) -> Result<RepoSpawnGate<'_>, crate::identity::IdentityError> {
        let context = self.context.with_repo_overrides(repo_root)?;
        Ok(RepoSpawnGate {
            gate: self,
            context,
        })
    }
}

pub(crate) struct RepoSpawnGate<'a> {
    gate: &'a SpawnGate,
    context: AuditContext,
}

impl RepoSpawnGate<'_> {
    pub(crate) fn request(
        &self,
        parent_task: TaskSummary,
        identity: impl Into<String>,
        subtask: impl Into<String>,
    ) -> SpawnRequest {
        SpawnRequest::derive(self.context.catalog(), parent_task, identity, subtask)
    }

    pub(crate) fn request_with_caller(
        &self,
        parent_task: TaskSummary,
        identity: impl Into<String>,
        subtask: impl Into<String>,
        effect: Option<EffectClass>,
        dev_loop: Option<DevLoop>,
    ) -> SpawnRequest {
        let catalog = self.context.catalog();
        SpawnRequest::derive_tightened(catalog, parent_task, identity, subtask, effect, dev_loop)
    }

    pub(crate) async fn check(&self, request: SpawnRequest) -> Result<Allowed, Refused> {
        self.gate.check_in(request, &self.context).await
    }
}

fn reconcile_with_catalog(
    request: &SpawnRequest,
    context: &AuditContext,
    outcome: AuditOutcome,
) -> AuditOutcome {
    let known = context.catalog().get(&request.identity).is_some();
    if !outcome.verdict.is_allow() || known {
        return outcome;
    }
    let detail = "the auditor allowed an identity absent from its own catalog";
    let reason = Reason::new(ReasonCode::UnknownIdentity, detail);
    AuditOutcome {
        verdict: SpawnVerdict::block(vec![reason]),
        record: outcome.record,
    }
}

fn identity_for(request: &SpawnRequest, context: &AuditContext) -> AgentIdentity {
    match context.catalog().get(&request.identity) {
        Some(identity) => identity.clone(),
        None => unreachable!("reconcile_with_catalog only allows a known identity through"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auditor::llm::tests::MockProvider;
    use crate::auditor::request::tests::request;
    use crate::auditor::rules::tests::context;
    use crate::auditor::{ModelAuditor, RuleAuditor, VerdictKind};
    use crate::effects::EffectClass;
    use crate::identity::DevLoop;
    use std::error::Error as _;
    use std::sync::Mutex;

    fn fitting() -> SpawnRequest {
        request(
            "rust-implementer",
            "Add a test.",
            DevLoop::Inner,
            EffectClass::Workspace,
        )
    }

    #[derive(Default)]
    struct Containers {
        log: Mutex<Vec<String>>,
        broken: bool,
    }

    #[async_trait]
    impl crate::model_gate::ModelBackend for Containers {
        async fn start(&self, model: &str) -> Result<String, String> {
            if self.broken {
                return Err("no image".to_string());
            }
            self.log.lock().unwrap().push(format!("start {model}"));
            Ok(model.to_string())
        }
        async fn stop(&self, model: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("stop {model}"));
            Ok(())
        }
    }

    fn managed_spawn_gate(
        broken: bool,
    ) -> (
        std::sync::Arc<Containers>,
        std::sync::Arc<crate::managed_models::ManagedModels>,
        SpawnGate,
    ) {
        let containers = std::sync::Arc::new(Containers {
            broken,
            ..Containers::default()
        });
        let models = crate::managed_models::ManagedModels::new(
            crate::model_gate::ModelGate::new(containers.clone(), std::num::NonZeroUsize::MIN),
            Box::new(|_| unreachable!("a rule auditor asks no model")),
        );
        let gate = SpawnGate::new(
            Box::new(RuleAuditor::new()),
            AuditLog::in_memory(),
            context(true),
        );
        gate.set_models(models.clone(), "auditor-model");
        (containers, models, gate)
    }

    #[tokio::test]
    async fn a_managed_spawn_audit_runs_with_its_model_up_and_releases_it() {
        let (containers, models, gate) = managed_spawn_gate(false);
        assert!(gate.check(fitting()).await.is_ok());
        let key = crate::model_gate::RequestKey {
            at: jiff::Timestamp::now(),
            seq: 0,
        };
        drop(models.reserve("next", key).admit().await.unwrap());
        assert_eq!(
            containers.log.lock().unwrap()[..3],
            ["start auditor-model", "stop auditor-model", "start next"]
        );
    }

    #[tokio::test]
    async fn a_managed_spawn_audit_fails_closed_when_its_model_cannot_start() {
        let (_containers, _models, gate) = managed_spawn_gate(true);
        let refused = gate.check(fitting()).await.unwrap_err();
        assert!(matches!(refused, Refused::AuditFailed(_)), "{refused}");
        assert!(refused.to_string().contains("no image"), "{refused}");
    }

    #[tokio::test]
    async fn a_spawn_audit_inside_a_task_borrows_the_tasks_slot() {
        let (containers, models, gate) = managed_spawn_gate(false);
        let key = crate::model_gate::RequestKey {
            at: jiff::Timestamp::now(),
            seq: 0,
        };
        let permit = models.reserve("worker", key).admit().await.unwrap();
        let task = async {
            gate.check(fitting()).await.unwrap();
            models.prepare("worker").await.unwrap();
        };
        models.hold(permit, key, task).await;
        assert_eq!(
            containers.log.lock().unwrap()[..5],
            [
                "start worker",
                "stop worker",
                "start auditor-model",
                "stop auditor-model",
                "start worker"
            ]
        );
    }

    #[tokio::test]
    async fn allow_produces_an_allowed_proof_and_logs_it() {
        let gate = Gate::new(RuleAuditor::new(), AuditLog::in_memory());
        let request = fitting();
        let allowed = gate.check(request.clone(), &context(true)).await.unwrap();
        assert_eq!(allowed.request(), &request);
        assert_eq!(allowed.identity().name(), "rust-implementer");
        let (into_request, into_identity) = allowed.into_parts();
        assert_eq!(into_request, request);
        assert_eq!(into_identity.name(), "rust-implementer");
        let entries = gate.log().entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].verdict.is_allow());
    }

    #[tokio::test]
    async fn block_is_refused_and_logged() {
        let gate = Gate::new(RuleAuditor::new(), AuditLog::in_memory());
        let request = request(
            "rust-implementer",
            "Add a test.",
            DevLoop::Outer,
            EffectClass::Workspace,
        );
        let refused = gate.check(request, &context(true)).await.unwrap_err();
        match &refused {
            Refused::Verdict { verdict, record } => {
                assert_eq!(verdict.kind(), VerdictKind::Block);
                assert_eq!(record.model, crate::auditor::RULE_AUDITOR_NAME);
            }
            other => panic!("expected Verdict, got {other:?}"),
        }
        assert!(refused.to_string().starts_with("spawn refused: block:"));
        assert!(refused.source().is_none());
        assert_eq!(gate.log().entries().unwrap().len(), 1);
    }

    #[derive(Default)]
    struct RecordingHook {
        seen: Mutex<Vec<SpawnEscalation>>,
    }

    #[async_trait]
    impl SpawnEscalationHook for RecordingHook {
        async fn on_escalate(&self, escalation: &SpawnEscalation) {
            self.seen.lock().unwrap().push(escalation.clone());
        }
    }

    #[tokio::test]
    async fn escalate_is_refused_logged_and_calls_the_hook() {
        let hook = RecordingHook::default();
        let gate = Gate::with_hook(RuleAuditor::new(), AuditLog::in_memory(), hook);
        let request = request(
            "rust-implementer",
            "Roll the fix out to the sandbox.",
            DevLoop::Inner,
            EffectClass::Sandbox,
        );
        let refused = gate
            .check(request.clone(), &context(false))
            .await
            .unwrap_err();
        match refused {
            Refused::Verdict { verdict, .. } => assert_eq!(verdict.kind(), VerdictKind::Escalate),
            other => panic!("expected Verdict, got {other:?}"),
        }
        let seen = gate.hook.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].request, request);
        assert_eq!(
            seen[0].suggested_identity_change.name,
            "rust-implementer-sandbox"
        );
        assert_eq!(gate.log().entries().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn noop_hook_does_nothing_and_new_uses_it() {
        NoopEscalationHook
            .on_escalate(&SpawnEscalation {
                request: fitting(),
                reasons: vec![],
                suggested_identity_change: crate::auditor::CardSuggestion::widen(
                    &crate::identity::example(),
                    DevLoop::Outer,
                    EffectClass::Sandbox,
                    "r",
                ),
                record: AuditRecord {
                    model: "m".to_string(),
                    prompt_hash: "h".to_string(),
                    rationale: "r".to_string(),
                },
            })
            .await;
        assert_eq!(NoopEscalationHook, NoopEscalationHook);
    }

    #[tokio::test]
    async fn audit_failure_is_refused_never_allowed() {
        let provider = MockProvider::replying(&[]);
        let gate = Gate::new(ModelAuditor::new(provider, "m"), AuditLog::in_memory());
        let request = fitting();
        let refused = gate.check(request, &context(true)).await.unwrap_err();
        assert!(matches!(refused, Refused::AuditFailed(_)));
        assert!(refused
            .to_string()
            .starts_with("spawn refused: audit failed:"));
        assert!(refused.source().is_some());
        assert_eq!(gate.log().entries().unwrap().len(), 0);
    }

    struct AlwaysAllows;

    #[async_trait]
    impl Auditor for AlwaysAllows {
        fn name(&self) -> &str {
            "always-allows"
        }

        async fn review_spawn(
            &self,
            _request: &SpawnRequest,
            _context: &AuditContext,
        ) -> Result<SpawnVerdict, AuditError> {
            Ok(SpawnVerdict::Allow)
        }
    }

    #[tokio::test]
    async fn allow_for_an_identity_absent_from_the_catalog_is_downgraded_to_a_block() {
        let gate = Gate::new(AlwaysAllows, AuditLog::in_memory());
        let request = request("ghost", "Anything.", DevLoop::Inner, EffectClass::None);
        let refused = gate.check(request, &context(true)).await.unwrap_err();
        match refused {
            Refused::Verdict { verdict, .. } => {
                assert_eq!(verdict.kind(), VerdictKind::Block);
                assert_eq!(
                    verdict.reasons()[0].code,
                    crate::auditor::ReasonCode::UnknownIdentity
                );
            }
            other => panic!("expected Verdict, got {other:?}"),
        }
        let entries = gate.log().entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].verdict.is_allow());
    }

    #[tokio::test]
    async fn a_log_write_failure_refuses_even_an_allow() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_directory = dir.path().join("blocker");
        std::fs::write(&not_a_directory, b"x").unwrap();
        let log = AuditLog::file(not_a_directory.join("audit.jsonl"));
        let gate = Gate::new(RuleAuditor::new(), log);
        let refused = gate.check(fitting(), &context(true)).await.unwrap_err();
        assert!(matches!(refused, Refused::AuditFailed(AuditError::Log(_))));
    }

    #[tokio::test]
    async fn spawn_gate_checks_against_its_own_context_and_logs() {
        let spawn_gate = SpawnGate::new(
            Box::new(RuleAuditor::new()),
            AuditLog::in_memory(),
            context(true),
        );
        assert_eq!(spawn_gate.context().auditor().name(), "auditor");
        let allowed = spawn_gate.check(fitting()).await.unwrap();
        assert_eq!(allowed.identity().name(), "rust-implementer");
        let refused = spawn_gate
            .check(request(
                "rust-implementer",
                "Add a test.",
                DevLoop::Outer,
                EffectClass::Workspace,
            ))
            .await
            .unwrap_err();
        assert!(matches!(refused, Refused::Verdict { .. }));
        assert_eq!(spawn_gate.log().entries().unwrap().len(), 2);
    }

    #[test]
    fn request_with_caller_only_tightens_what_the_text_derives() {
        let spawn_gate = SpawnGate::new(
            Box::new(RuleAuditor::new()),
            AuditLog::in_memory(),
            context(true),
        );
        let parent = || TaskSummary::new("t", "d", "github.com/example/repo");
        let raised = spawn_gate.request_with_caller(
            parent(),
            "rust-implementer",
            "Add a test.",
            Some(EffectClass::Production),
            None,
        );
        assert_eq!(raised.requested_effect, EffectClass::Production);
        let held = spawn_gate.request_with_caller(
            parent(),
            "rust-implementer",
            "Deploy build 42 to production.",
            Some(EffectClass::Workspace),
            Some(DevLoop::Inner),
        );
        assert_eq!(held.requested_effect, EffectClass::Production);
        assert_eq!(held.dev_loop, DevLoop::Outer);
        let plain =
            spawn_gate.request_with_caller(parent(), "rust-implementer", "Add a test.", None, None);
        assert_eq!(plain.requested_effect, EffectClass::None);
        assert_eq!(plain.dev_loop, DevLoop::Inner);
    }

    #[tokio::test]
    async fn spawn_gate_with_hook_notifies_on_escalation_only() {
        use std::sync::Arc;
        struct Shared(Arc<RecordingHook>);
        #[async_trait]
        impl SpawnEscalationHook for Shared {
            async fn on_escalate(&self, escalation: &SpawnEscalation) {
                self.0.on_escalate(escalation).await
            }
        }
        let hook = Arc::new(RecordingHook::default());
        let spawn_gate = SpawnGate::with_hook(
            Box::new(RuleAuditor::new()),
            AuditLog::in_memory(),
            context(true),
            Box::new(Shared(Arc::clone(&hook))),
        );
        spawn_gate.check(fitting()).await.unwrap();
        assert!(hook.seen.lock().unwrap().is_empty());
        let escalated = spawn_gate.request(
            TaskSummary::new("t", "d", "github.com/example/repo"),
            "deployer",
            "Deploy build 42 to the production environment.",
        );
        let refused = spawn_gate.check(escalated).await.unwrap_err();
        match refused {
            Refused::Verdict { verdict, .. } => assert_eq!(verdict.kind(), VerdictKind::Escalate),
            other => panic!("expected Verdict, got {other:?}"),
        }
        assert_eq!(hook.seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_boxed_auditor_delegates_every_method() {
        let boxed: Box<dyn Auditor> = Box::new(RuleAuditor::new());
        assert_eq!(boxed.name(), crate::auditor::RULE_AUDITOR_NAME);
        let request = fitting();
        let verdict = boxed.review_spawn(&request, &context(true)).await.unwrap();
        assert!(verdict.is_allow());
        let outcome = boxed.audit_spawn(&request, &context(true)).await.unwrap();
        assert!(outcome.verdict.is_allow());
    }

    #[test]
    fn allowed_exposes_the_audited_repo_and_model() {
        let identity = context(true)
            .catalog()
            .get("rust-implementer")
            .unwrap()
            .clone();
        let allowed = Allowed::new(fitting(), identity);
        assert_eq!(allowed.repo(), fitting().parent_task.repo);
        assert_eq!(allowed.model(), "gemma4:e4b");
    }

    #[test]
    fn a_repo_gate_derives_requests_from_the_layered_identity() {
        use crate::auditor::test_support::fixture_gate;
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path().join(".nanna/agents");
        std::fs::create_dir_all(&dir).unwrap();
        let narrowed = include_str!(
            "../../tests/fixtures/identities/repo/.nanna/agents/rust-implementer.toml"
        )
        .replace(r#"loop = "inner""#, r#"loop = "middle""#);
        std::fs::write(dir.join("rust-implementer.toml"), narrowed).unwrap();
        let parent = || TaskSummary::new("t", "d", "github.com/example/repo");
        let spawn_gate = fixture_gate();
        let base = spawn_gate.request(parent(), "rust-implementer", "Add a test.");
        assert_eq!(base.dev_loop, DevLoop::Inner);
        let repo_gate = spawn_gate.for_repo(repo.path()).unwrap();
        let plain = repo_gate.request(parent(), "rust-implementer", "Add a test.");
        assert_eq!(plain.dev_loop, DevLoop::Middle);
        let caller =
            repo_gate.request_with_caller(parent(), "rust-implementer", "Add a test.", None, None);
        assert_eq!(caller.dev_loop, DevLoop::Middle);
    }
}
