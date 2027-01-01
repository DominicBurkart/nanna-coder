//! Deterministic action review: effect ceiling, availability window and
//! coordination lease.

use super::{ActionAuditError, ActionAuditor, ActionContext, ActionReview, ActionVerdict};
use crate::auditor::{Reason, ReasonCode};
use crate::container::NetworkPolicy;
use crate::effects::EffectClass;
use crate::leases::{self, Lease, LeaseStore};
use crate::tools::PATH_UNSCOPABLE_TOOLS;
use crate::windows::{EffectLevel, Window, WindowSet};
use async_trait::async_trait;
use jiff::SignedDuration;
use std::sync::Arc;

/// Name the rule action auditor records against its verdicts.
pub const RULE_ACTION_AUDITOR_NAME: &str = "rule-action-auditor";

pub(crate) const RUN_COMMAND_TOOL: &str = "run_command";

pub(super) fn is_networked_command(review: &ActionReview, ctx: &ActionContext<'_>) -> bool {
    let networked = NetworkPolicy::for_ceiling(ctx.max_effect) == NetworkPolicy::Enabled;
    networked && PATH_UNSCOPABLE_TOOLS.contains(&review.tool.as_str())
}

type Inspector = fn(&str, &serde_json::Value) -> Result<(), String>;

/// What [`RuleActionAuditor::evaluate`] reached: a final decision, or a
/// deferral that only a model may resolve.
///
/// Crate-private: [`ModelActionAuditor`](super::ModelActionAuditor) matches
/// on it directly so a rule `Block` can short-circuit the model call, while
/// [`RuleActionAuditor`]'s own [`ActionAuditor`] impl turns a deferral into
/// a `Block` (`Repository`/`Ci`) or an `Escalate` (`Sandbox`/`Production`),
/// since a bare rule auditor has no model to ask.
pub(crate) enum RuleOutcome {
    /// The rules alone decide the outcome.
    Decided(ActionVerdict),
    /// The ceiling (`Repository`/`Ci`) or the window and lease checks
    /// (`Sandbox`/`Production`) passed; only a configured model may allow
    /// the action.
    NeedsModel(Vec<Lease>),
}

/// Cheap, deterministic review used by unit tests, and as the first pass of
/// [`ModelActionAuditor`](super::ModelActionAuditor).
///
/// Every call is first compared against the identity's effect ceiling
/// (defense in depth: RBAC should already keep an over-ceiling call out of
/// the tool registry, but the gate checks again) and blocked above it, before
/// any lease or model step. `None`/`Workspace` calls within the ceiling are
/// allowed: the inner loop is isolated by container design. The exception is
/// a tool in [`PATH_UNSCOPABLE_TOOLS`] under a ceiling whose container has a network
/// ([`NetworkPolicy::for_ceiling`]): it needs a model, takes no window or
/// lease, and a bare rule auditor blocks it. A
/// `Repository`/`Ci` call within the ceiling still needs a model to
/// sign off, so a bare [`RuleActionAuditor`] blocks it with a reason naming
/// the missing model. `Sandbox`/`Production` calls first require the
/// action's target availability window to be open and the coordination
/// lease it needs to be held; a rule auditor used alone can never allow one
/// of these either, so a bare [`RuleActionAuditor`] escalates once window
/// and lease checks pass.
///
/// ```
/// use nanna::action_auditor::{ActionAuditor, ActionContext, ActionReview, RuleActionAuditor};
/// use nanna::auditor::{ReasonCode, VerdictKind};
/// use nanna::effects::EffectClass;
/// use nanna::leases::{InMemoryLeaseStore, LeaseContext};
/// use nanna::task::TaskId;
/// use nanna::windows::WindowSet;
/// use std::sync::Arc;
///
/// # #[tokio::main]
/// # async fn main() {
/// let rules = RuleActionAuditor::new(
///     Arc::new(WindowSet::default()),
///     Arc::new(InMemoryLeaseStore::default()),
///     jiff::SignedDuration::from_mins(10),
/// );
///
/// let review = ActionReview {
///     identity: "rust-implementer".to_string(),
///     task_id: TaskId("t1".to_string()),
///     tool: "github_pr_status".to_string(),
///     args: serde_json::json!({}),
///     effect_class: EffectClass::Repository,
///     prior_actions: vec![],
/// };
/// let ctx = ActionContext {
///     max_effect: EffectClass::Repository,
///     window: None,
///     lease: LeaseContext::default(),
///     now: jiff::Timestamp::now(),
///     task: "",
/// };
/// let verdict = rules.review_action(&review, &ctx).await.unwrap();
/// assert_eq!(verdict.kind(), VerdictKind::Block);
///
/// let over_ceiling = ActionContext { max_effect: EffectClass::Workspace, ..ctx };
/// let verdict = rules.review_action(&review, &over_ceiling).await.unwrap();
/// assert_eq!(verdict.kind(), VerdictKind::Block);
/// assert_eq!(verdict.reasons()[0].code, ReasonCode::EffectAboveCeiling);
/// # }
/// ```
pub struct RuleActionAuditor {
    windows: Arc<WindowSet>,
    leases: Arc<dyn LeaseStore>,
    lease_ttl: SignedDuration,
    inspector: Inspector,
}

impl std::fmt::Debug for RuleActionAuditor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuleActionAuditor")
            .field("lease_ttl", &self.lease_ttl)
            .finish()
    }
}

impl RuleActionAuditor {
    /// A rule action auditor checking windows in `windows` and acquiring
    /// leases from `leases` with `lease_ttl`.
    pub fn new(
        windows: Arc<WindowSet>,
        leases: Arc<dyn LeaseStore>,
        lease_ttl: SignedDuration,
    ) -> Self {
        Self {
            windows,
            leases,
            lease_ttl,
            inspector: super::commands::inspect,
        }
    }

    /// Replace the `run_command` content inspector, which by default is
    /// `commands::inspect`.
    pub fn with_inspector(mut self, inspector: Inspector) -> Self {
        self.inspector = inspector;
        self
    }

    /// Apply every rule to `review` and return the outcome.
    pub(crate) fn evaluate(&self, review: &ActionReview, ctx: &ActionContext<'_>) -> RuleOutcome {
        if review.tool == RUN_COMMAND_TOOL {
            if let Err(detail) = (self.inspector)(&review.tool, &review.args) {
                return RuleOutcome::Decided(ActionVerdict::block(vec![Reason::new(
                    ReasonCode::Other,
                    detail,
                )]));
            }
        }
        let ceiling = self.ceiling_check(review, ctx);
        if !ceiling.is_allow() {
            return RuleOutcome::Decided(ceiling);
        }
        if is_networked_command(review, ctx) && review.effect_class <= EffectClass::Workspace {
            return RuleOutcome::NeedsModel(Vec::new());
        }
        match review.effect_class {
            EffectClass::None | EffectClass::Workspace => {
                RuleOutcome::Decided(ActionVerdict::Allow)
            }
            EffectClass::Repository | EffectClass::Ci => RuleOutcome::NeedsModel(Vec::new()),
            EffectClass::Sandbox => {
                self.window_and_lease_check(review, ctx, leases::Effect::Sandbox)
            }
            EffectClass::Production => {
                self.window_and_lease_check(review, ctx, leases::Effect::Production)
            }
        }
    }

    fn ceiling_check(&self, review: &ActionReview, ctx: &ActionContext<'_>) -> ActionVerdict {
        if review.effect_class > ctx.max_effect {
            let reason = Reason::new(
                ReasonCode::EffectAboveCeiling,
                format!(
                    "`{}` is `{}` but `{}` is capped at `{}`",
                    review.tool, review.effect_class, review.identity, ctx.max_effect
                ),
            );
            return ActionVerdict::block(vec![reason]);
        }
        ActionVerdict::Allow
    }

    pub(crate) fn release(&self, taken: &[Lease]) {
        for lease in taken.iter().rev() {
            if let Err(e) = self.leases.release(lease) {
                tracing::error!(lease = %lease.name, error = %e, "Failed to release an action lease after a refused review");
            }
        }
    }

    fn named_window_block(&self, window: &str, ctx: &ActionContext<'_>) -> Option<ActionVerdict> {
        match self.windows.is_open(window, ctx.now) {
            Ok(true) => None,
            Ok(false) => Some(ActionVerdict::block(vec![Reason::new(
                ReasonCode::WindowClosed,
                format!("window `{window}` is not open"),
            )])),
            Err(e) => Some(ActionVerdict::block(vec![Reason::new(
                ReasonCode::WindowClosed,
                format!("window `{window}`: {e}"),
            )])),
        }
    }

    fn covering_window_block(
        &self,
        review: &ActionReview,
        ctx: &ActionContext<'_>,
    ) -> Option<ActionVerdict> {
        let level = match review.effect_class {
            EffectClass::Sandbox => EffectLevel::Sandbox,
            _ => EffectLevel::Production,
        };
        let covering: Vec<&str> = self.windows.windows_for(level).map(Window::name).collect();
        if covering.is_empty() {
            return Some(ActionVerdict::block(vec![Reason::new(
                ReasonCode::WindowClosed,
                format!("no availability window configured for `{}`", review.tool),
            )]));
        }
        let open = covering
            .iter()
            .any(|name| self.windows.is_open(name, ctx.now).unwrap_or(false));
        if open {
            None
        } else {
            Some(ActionVerdict::block(vec![Reason::new(
                ReasonCode::WindowClosed,
                format!("no `{level}` window is open"),
            )]))
        }
    }

    fn window_and_lease_check(
        &self,
        review: &ActionReview,
        ctx: &ActionContext<'_>,
        effect: leases::Effect,
    ) -> RuleOutcome {
        let blocked = match ctx.window {
            Some(window) => self.named_window_block(window, ctx),
            None => self.covering_window_block(review, ctx),
        };
        if let Some(verdict) = blocked {
            return RuleOutcome::Decided(verdict);
        }
        let names = match leases::required_leases(effect, &ctx.lease) {
            Ok(names) => names,
            Err(e) => {
                let reason = Reason::new(ReasonCode::LeaseUnavailable, e.to_string());
                return RuleOutcome::Decided(ActionVerdict::block(vec![reason]));
            }
        };
        let held_before: Vec<leases::LeaseName> = self
            .leases
            .snapshot()
            .unwrap_or_default()
            .into_iter()
            .filter(|lease| lease.holder == review.task_id.0 && !lease.is_expired(ctx.now))
            .map(|lease| lease.name)
            .collect();
        match leases::acquire_all(
            self.leases.as_ref(),
            &names,
            &review.task_id.0,
            self.lease_ttl,
            ctx.now,
        ) {
            Ok(taken) => RuleOutcome::NeedsModel(
                taken
                    .into_iter()
                    .filter(|lease| !held_before.contains(&lease.name))
                    .collect(),
            ),
            Err(e) => {
                let reason = Reason::new(ReasonCode::LeaseUnavailable, e.to_string());
                RuleOutcome::Decided(ActionVerdict::block(vec![reason]))
            }
        }
    }
}

#[async_trait]
impl ActionAuditor for RuleActionAuditor {
    fn name(&self) -> &str {
        RULE_ACTION_AUDITOR_NAME
    }

    async fn review_action(
        &self,
        review: &ActionReview,
        context: &ActionContext<'_>,
    ) -> Result<ActionVerdict, ActionAuditError> {
        Ok(match self.evaluate(review, context) {
            RuleOutcome::Decided(verdict) => verdict,
            RuleOutcome::NeedsModel(fresh) => {
                self.release(&fresh);
                let reason = Reason::new(
                    ReasonCode::Other,
                    format!(
                        "`{}` is `{}`; a configured model must also review it, and this auditor has no model attached",
                        review.tool, review.effect_class
                    ),
                );
                match review.effect_class {
                    EffectClass::Sandbox | EffectClass::Production => {
                        ActionVerdict::escalate(vec![reason])
                    }
                    _ => ActionVerdict::block(vec![reason]),
                }
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::auditor::VerdictKind;
    use crate::leases::{InMemoryLeaseStore, LeaseContext, LeaseName, LeaseStore};
    use crate::task::TaskId;
    use jiff::Timestamp;

    pub(crate) fn windows() -> Arc<WindowSet> {
        Arc::new(
            WindowSet::parse(
                "[[window]]\nname = \"business-hours\"\ntimezone = \"UTC\"\ndays = [\"mon\", \"tue\", \"wed\", \"thu\", \"fri\"]\nstart = \"09:00\"\nend = \"17:00\"\napplies_to = [\"production\", \"sandbox\"]\n",
            )
            .unwrap(),
        )
    }

    pub(crate) fn auditor() -> RuleActionAuditor {
        RuleActionAuditor::new(
            windows(),
            Arc::new(InMemoryLeaseStore::default()),
            SignedDuration::from_mins(10),
        )
    }

    pub(crate) fn review(tool: &str, class: EffectClass) -> ActionReview {
        ActionReview {
            identity: "rust-implementer".to_string(),
            task_id: TaskId("t1".to_string()),
            tool: tool.to_string(),
            args: serde_json::json!({}),
            effect_class: class,
            prior_actions: vec![],
        }
    }

    /// 2026-09-28 is a Monday.
    fn open_monday() -> jiff::Timestamp {
        "2026-09-28T10:00:00Z".parse::<Timestamp>().unwrap()
    }

    fn closed_saturday() -> jiff::Timestamp {
        "2026-10-03T10:00:00Z".parse::<Timestamp>().unwrap()
    }

    fn ctx<'a>(
        max_effect: EffectClass,
        window: Option<&'a str>,
        lease: LeaseContext<'a>,
    ) -> ActionContext<'a> {
        ActionContext {
            max_effect,
            window,
            lease,
            now: open_monday(),
            task: "",
        }
    }

    #[tokio::test]
    async fn none_and_workspace_within_the_ceiling_are_allowed() {
        let rules = auditor();
        for class in [EffectClass::None, EffectClass::Workspace] {
            let review = review("read_file", class);
            let context = ctx(class, None, LeaseContext::default());
            assert_eq!(
                rules.review_action(&review, &context).await.unwrap(),
                ActionVerdict::Allow
            );
        }
    }

    #[tokio::test]
    async fn a_call_above_the_ceiling_is_blocked_for_every_class() {
        let rules = auditor();
        let lease = LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            environment: Some("prod"),
            ..LeaseContext::default()
        };
        let cases = [
            (EffectClass::Workspace, EffectClass::None),
            (EffectClass::Repository, EffectClass::Workspace),
            (EffectClass::Ci, EffectClass::Repository),
            (EffectClass::Sandbox, EffectClass::Workspace),
            (EffectClass::Production, EffectClass::Workspace),
            (EffectClass::Production, EffectClass::Sandbox),
        ];
        for (class, ceiling) in cases {
            let review = review("deploy", class);
            let context = ctx(ceiling, Some("business-hours"), lease);
            let verdict = rules.review_action(&review, &context).await.unwrap();
            assert_eq!(verdict.kind(), VerdictKind::Block, "{class} over {ceiling}");
            assert_eq!(
                verdict.reasons()[0].code,
                ReasonCode::EffectAboveCeiling,
                "{class} over {ceiling}"
            );
        }
    }

    #[tokio::test]
    async fn an_over_ceiling_deploy_takes_no_lease() {
        let store = Arc::new(InMemoryLeaseStore::default());
        let rules = RuleActionAuditor::new(windows(), store.clone(), SignedDuration::from_mins(10));
        let lease = LeaseContext {
            repo: "example/repo",
            environment: Some("prod"),
            ..LeaseContext::default()
        };
        let review = review("deploy", EffectClass::Production);
        let context = ctx(EffectClass::Workspace, Some("business-hours"), lease);
        rules.review_action(&review, &context).await.unwrap();
        assert!(store.snapshot().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_shell_on_a_networked_card_is_never_allowed_by_rules_alone() {
        let store = Arc::new(InMemoryLeaseStore::default());
        let rules = RuleActionAuditor::new(windows(), store.clone(), SignedDuration::from_mins(10));
        for ceiling in [
            EffectClass::Repository,
            EffectClass::Ci,
            EffectClass::Sandbox,
            EffectClass::Production,
        ] {
            let mut review = review("run_command", EffectClass::Workspace);
            review.args = serde_json::json!({ "command": "ls" });
            let context = ctx(ceiling, None, LeaseContext::default());
            let verdict = rules.review_action(&review, &context).await.unwrap();
            assert_eq!(verdict.kind(), VerdictKind::Block, "{ceiling}");
            assert!(verdict.reasons()[0].detail.contains("model"), "{ceiling}");
        }
        assert!(store.snapshot().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cargo_on_a_networked_card_is_never_allowed_by_rules_alone() {
        let rules = auditor();
        for tool in PATH_UNSCOPABLE_TOOLS {
            let mut cargo = review(tool, EffectClass::Workspace);
            cargo.args = serde_json::json!({ "command": "ls" });
            let networked = ctx(EffectClass::Repository, None, LeaseContext::default());
            let verdict = rules.review_action(&cargo, &networked).await.unwrap();
            assert_eq!(verdict.kind(), VerdictKind::Block, "{tool}");
            assert!(verdict.reasons()[0].detail.contains("model"), "{tool}");
            let offline = ctx(EffectClass::Workspace, None, LeaseContext::default());
            let verdict = rules.review_action(&cargo, &offline).await.unwrap();
            assert!(verdict.is_allow(), "{tool}");
        }
    }

    #[tokio::test]
    async fn without_a_network_the_rules_alone_still_allow_a_shell() {
        let rules = auditor();
        let mut shell = review("run_command", EffectClass::Workspace);
        shell.args = serde_json::json!({ "command": "ls" });
        let context = ctx(EffectClass::Workspace, None, LeaseContext::default());
        assert!(rules
            .review_action(&shell, &context)
            .await
            .unwrap()
            .is_allow());
        let write = review("write_file", EffectClass::Workspace);
        let context = ctx(EffectClass::Production, None, LeaseContext::default());
        assert!(rules
            .review_action(&write, &context)
            .await
            .unwrap()
            .is_allow());
    }

    #[tokio::test]
    async fn repository_and_ci_within_ceiling_are_blocked_without_a_model() {
        let rules = auditor();
        for class in [EffectClass::Repository, EffectClass::Ci] {
            let review = review("github_pr_status", class);
            let context = ctx(class, None, LeaseContext::default());
            let verdict = rules.review_action(&review, &context).await.unwrap();
            assert_eq!(verdict.kind(), VerdictKind::Block, "{class}");
            assert!(
                verdict.reasons()[0].detail.contains("model"),
                "{class}: {:?}",
                verdict.reasons()
            );
        }
    }

    #[tokio::test]
    async fn repository_above_ceiling_is_blocked() {
        let rules = auditor();
        let review = review("github_pr_status", EffectClass::Repository);
        let context = ctx(EffectClass::Workspace, None, LeaseContext::default());
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Block);
        assert_eq!(verdict.reasons()[0].code, ReasonCode::EffectAboveCeiling);
        assert!(verdict.reasons()[0].detail.contains("github_pr_status"));
    }

    #[tokio::test]
    async fn ci_above_ceiling_is_blocked() {
        let rules = auditor();
        let review = review("ci_trigger", EffectClass::Ci);
        let context = ctx(EffectClass::Repository, None, LeaseContext::default());
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Block);
    }

    fn auditor_over(windows: WindowSet) -> RuleActionAuditor {
        RuleActionAuditor::new(
            Arc::new(windows),
            Arc::new(InMemoryLeaseStore::default()),
            SignedDuration::from_mins(10),
        )
    }

    fn sandbox_lease() -> LeaseContext<'static> {
        LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            ..LeaseContext::default()
        }
    }

    fn production_lease() -> LeaseContext<'static> {
        LeaseContext {
            repo: "example/repo",
            environment: Some("production"),
            ..LeaseContext::default()
        }
    }

    #[tokio::test]
    async fn an_unnamed_window_is_resolved_from_the_windows_covering_the_level() {
        let rules = auditor();
        for (class, lease) in [
            (EffectClass::Sandbox, sandbox_lease()),
            (EffectClass::Production, production_lease()),
        ] {
            let review = review("deploy", class);
            let context = ctx(class, None, lease);
            let verdict = rules.review_action(&review, &context).await.unwrap();
            assert_eq!(verdict.kind(), VerdictKind::Escalate, "{class}");
        }
    }

    #[tokio::test]
    async fn an_unnamed_window_that_is_closed_blocks_both_levels() {
        let rules = auditor();
        for (class, lease) in [
            (EffectClass::Sandbox, sandbox_lease()),
            (EffectClass::Production, production_lease()),
        ] {
            let review = review("deploy", class);
            let mut context = ctx(class, None, lease);
            context.now = closed_saturday();
            let verdict = rules.review_action(&review, &context).await.unwrap();
            assert_eq!(verdict.kind(), VerdictKind::Block, "{class}");
            assert_eq!(verdict.reasons()[0].code, ReasonCode::WindowClosed);
            assert!(verdict.reasons()[0].detail.contains(&class.to_string()));
        }
    }

    #[tokio::test]
    async fn an_unnamed_window_with_no_window_covering_the_level_blocks() {
        for windows in [
            WindowSet::default(),
            WindowSet::parse(
                "[[window]]\nname = \"prod-only\"\ntimezone = \"UTC\"\ndays = [\"mon\"]\nstart = \"00:00\"\nend = \"23:59\"\napplies_to = [\"production\"]\n",
            )
            .unwrap(),
        ] {
            let rules = auditor_over(windows);
            let review = review("sandbox_deploy", EffectClass::Sandbox);
            let context = ctx(EffectClass::Sandbox, None, sandbox_lease());
            let verdict = rules.review_action(&review, &context).await.unwrap();
            assert_eq!(verdict.kind(), VerdictKind::Block);
            assert_eq!(verdict.reasons()[0].code, ReasonCode::WindowClosed);
            assert!(verdict.reasons()[0]
                .detail
                .contains("no availability window configured"));
        }
    }

    #[tokio::test]
    async fn sandbox_outside_its_window_is_blocked_before_reaching_the_tool() {
        let rules = auditor();
        let review = review("sandbox_deploy", EffectClass::Sandbox);
        let lease = LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            ..LeaseContext::default()
        };
        let mut context = ctx(EffectClass::Sandbox, Some("business-hours"), lease);
        context.now = closed_saturday();
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Block);
        assert_eq!(verdict.reasons()[0].code, ReasonCode::WindowClosed);
        assert!(verdict.reasons()[0].detail.contains("business-hours"));
    }

    #[tokio::test]
    async fn sandbox_with_an_unknown_window_is_blocked() {
        let rules = auditor();
        let review = review("sandbox_deploy", EffectClass::Sandbox);
        let lease = LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            ..LeaseContext::default()
        };
        let context = ctx(EffectClass::Sandbox, Some("no-such-window"), lease);
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Block);
        assert_eq!(verdict.reasons()[0].code, ReasonCode::WindowClosed);
    }

    #[tokio::test]
    async fn sandbox_with_missing_lease_context_is_blocked() {
        let rules = auditor();
        let review = review("sandbox_deploy", EffectClass::Sandbox);
        let lease = LeaseContext {
            repo: "example/repo",
            ..LeaseContext::default()
        };
        let context = ctx(EffectClass::Sandbox, Some("business-hours"), lease);
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Block);
        assert_eq!(verdict.reasons()[0].code, ReasonCode::LeaseUnavailable);
    }

    #[tokio::test]
    async fn production_without_its_lease_held_is_blocked() {
        let store = Arc::new(InMemoryLeaseStore::default());
        store
            .acquire(
                &LeaseName::deploy("example/repo", "prod"),
                "other-task",
                SignedDuration::from_mins(10),
                open_monday(),
            )
            .unwrap();
        let rules = RuleActionAuditor::new(windows(), store, SignedDuration::from_mins(10));
        let review = review("prod_rollout", EffectClass::Production);
        let lease = LeaseContext {
            repo: "example/repo",
            environment: Some("prod"),
            ..LeaseContext::default()
        };
        let context = ctx(EffectClass::Production, Some("business-hours"), lease);
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Block);
        assert_eq!(verdict.reasons()[0].code, ReasonCode::LeaseUnavailable);
    }

    #[tokio::test]
    async fn sandbox_with_window_open_and_lease_held_escalates_without_a_model() {
        let rules = auditor();
        let review = review("sandbox_deploy", EffectClass::Sandbox);
        let lease = LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            ..LeaseContext::default()
        };
        let context = ctx(EffectClass::Sandbox, Some("business-hours"), lease);
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Escalate);
    }

    pub(crate) struct UnreleasableStore(pub(crate) InMemoryLeaseStore);

    impl LeaseStore for UnreleasableStore {
        fn acquire(
            &self,
            name: &leases::LeaseName,
            holder: &str,
            ttl: SignedDuration,
            now: jiff::Timestamp,
        ) -> Result<leases::Lease, leases::LeaseError> {
            self.0.acquire(name, holder, ttl, now)
        }

        fn renew(
            &self,
            lease: &leases::Lease,
            ttl: SignedDuration,
            now: jiff::Timestamp,
        ) -> Result<leases::Lease, leases::LeaseError> {
            self.0.renew(lease, ttl, now)
        }

        fn release(&self, lease: &leases::Lease) -> Result<(), leases::LeaseError> {
            Err(leases::LeaseError::NotHeld {
                name: lease.name.clone(),
            })
        }

        fn release_all(&self, holder: &str) -> Result<Vec<leases::Lease>, leases::LeaseError> {
            self.0.release_all(holder)
        }

        fn expired(&self, now: jiff::Timestamp) -> Result<Vec<leases::Lease>, leases::LeaseError> {
            self.0.expired(now)
        }

        fn snapshot(&self) -> Result<Vec<leases::Lease>, leases::LeaseError> {
            self.0.snapshot()
        }
    }

    #[tokio::test]
    async fn a_failed_release_does_not_change_the_refusal() {
        let store = Arc::new(UnreleasableStore(InMemoryLeaseStore::default()));
        let rules = RuleActionAuditor::new(windows(), store.clone(), SignedDuration::from_mins(10));
        let review = review("sandbox_deploy", EffectClass::Sandbox);
        let lease = LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            ..LeaseContext::default()
        };
        let context = ctx(EffectClass::Sandbox, Some("business-hours"), lease);
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Escalate);
        assert!(!store.snapshot().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_bare_rule_escalation_releases_the_lease_it_took() {
        let store = Arc::new(InMemoryLeaseStore::default());
        let rules = RuleActionAuditor::new(windows(), store.clone(), SignedDuration::from_mins(10));
        let review = review("sandbox_deploy", EffectClass::Sandbox);
        let lease = LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            ..LeaseContext::default()
        };
        let context = ctx(EffectClass::Sandbox, Some("business-hours"), lease);
        let verdict = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Escalate);
        assert!(store.snapshot().unwrap().is_empty());
    }

    #[tokio::test]
    async fn re_acquiring_the_same_task_holder_renews_rather_than_blocks() {
        let rules = auditor();
        let review = review("sandbox_deploy", EffectClass::Sandbox);
        let lease = LeaseContext {
            repo: "example/repo",
            pr: Some(7),
            ..LeaseContext::default()
        };
        let context = ctx(EffectClass::Sandbox, Some("business-hours"), lease);
        let first = rules.review_action(&review, &context).await.unwrap();
        let second = rules.review_action(&review, &context).await.unwrap();
        assert_eq!(first.kind(), VerdictKind::Escalate);
        assert_eq!(second.kind(), VerdictKind::Escalate);
    }

    static COUNTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn counting_inspector(_tool: &str, _args: &serde_json::Value) -> Result<(), String> {
        COUNTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn rejecting_inspector(tool: &str, args: &serde_json::Value) -> Result<(), String> {
        Err(format!("{tool} refused for {args}"))
    }

    fn passing_inspector(_tool: &str, _args: &serde_json::Value) -> Result<(), String> {
        Ok(())
    }

    fn run_command_review() -> ActionReview {
        let mut review = review(RUN_COMMAND_TOOL, EffectClass::Workspace);
        review.args = serde_json::json!({ "command": "echo hi" });
        review
    }

    #[tokio::test]
    async fn a_rejecting_inspector_blocks_run_command() {
        let rules = auditor().with_inspector(rejecting_inspector);
        let context = ctx(EffectClass::Workspace, None, LeaseContext::default());
        let verdict = rules
            .review_action(&run_command_review(), &context)
            .await
            .unwrap();
        assert_eq!(verdict.kind(), VerdictKind::Block);
        assert!(verdict.reasons()[0].detail.contains("run_command refused"));
        assert!(verdict.reasons()[0].detail.contains("echo hi"));
    }

    #[tokio::test]
    async fn a_passing_inspector_lets_run_command_through() {
        let rules = auditor().with_inspector(passing_inspector);
        let context = ctx(EffectClass::Workspace, None, LeaseContext::default());
        let verdict = rules
            .review_action(&run_command_review(), &context)
            .await
            .unwrap();
        assert_eq!(verdict, ActionVerdict::Allow);
    }

    #[tokio::test]
    async fn every_run_command_evaluation_calls_the_inspector_and_no_other_tool_does() {
        let rules = auditor().with_inspector(counting_inspector);
        let context = ctx(EffectClass::Workspace, None, LeaseContext::default());
        let before = COUNTED.load(std::sync::atomic::Ordering::SeqCst);
        for _ in 0..3 {
            rules
                .review_action(&run_command_review(), &context)
                .await
                .unwrap();
        }
        rules
            .review_action(&review("write_file", EffectClass::Workspace), &context)
            .await
            .unwrap();
        assert_eq!(
            COUNTED.load(std::sync::atomic::Ordering::SeqCst) - before,
            3
        );
    }

    #[tokio::test]
    async fn the_default_inspector_is_the_named_not_implemented_stub() {
        let rules = auditor();
        assert!(std::ptr::fn_addr_eq(
            rules.inspector,
            super::super::commands::inspect as Inspector
        ));
        let context = ctx(EffectClass::Workspace, None, LeaseContext::default());
        let verdict = rules
            .review_action(&run_command_review(), &context)
            .await
            .unwrap();
        assert_eq!(verdict, ActionVerdict::Allow);
    }

    #[test]
    fn debug_output_omits_stores_but_names_the_field_present() {
        let rules = auditor();
        assert!(format!("{rules:?}").contains("RuleActionAuditor"));
    }

    #[tokio::test]
    async fn name_is_the_stable_constant() {
        assert_eq!(auditor().name(), RULE_ACTION_AUDITOR_NAME);
    }
}
