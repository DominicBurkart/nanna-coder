use super::{Hook, HookDecision, HookEvent, ACTION_AUDIT_HOOK};
use crate::action_auditor::{
    ActionAuditLogEntry, ActionContext, ActionGate, ActionReview, ActionVerdict,
};
use crate::auditor::{Reason, ReasonCode};
use crate::effects::EffectClass;
use crate::leases::LeaseContext;
use crate::pr_binding::PrBindingCell;
use crate::tools::ActionSubject;
use async_trait::async_trait;
use chrono::Utc;
use std::sync::{Arc, Mutex};

const DENIALS_BEFORE_ESCALATION: usize = 3;

pub fn inspects_content(tool: &str) -> bool {
    tool == crate::action_auditor::RUN_COMMAND_TOOL
        || tool == crate::verify::VERIFIER_TOOL
        || crate::action_auditor::is_message_tool(tool)
}

pub fn reviews_call(tool: &str, class: EffectClass) -> bool {
    class >= EffectClass::Repository || inspects_content(tool)
}

/// The action auditor as a mandatory `pre_tool` hook. It reviews every call
/// [`reviews_call`] selects through the [`ActionGate`], logs each verdict and
/// upgrades the third denial of the task to an escalation. Its per-task
/// state lives here, so one registry owns one hook.
pub struct ActionAuditHook {
    wiring: Mutex<Option<(Arc<ActionGate>, ActionSubject)>>,
    pr_binding: PrBindingCell,
    prior: Mutex<Vec<EffectClass>>,
    denials: Mutex<usize>,
    log: Mutex<Vec<ActionAuditLogEntry>>,
}

impl ActionAuditHook {
    pub fn unconfigured(pr_binding: PrBindingCell) -> Self {
        Self {
            wiring: Mutex::new(None),
            pr_binding,
            prior: Mutex::new(Vec::new()),
            denials: Mutex::new(0),
            log: Mutex::new(Vec::new()),
        }
    }

    pub fn configure(&self, gate: Arc<ActionGate>, subject: ActionSubject) {
        *self.wiring.lock().expect("action audit wiring poisoned") = Some((gate, subject));
    }

    pub fn is_configured(&self) -> bool {
        self.wiring
            .lock()
            .expect("action audit wiring poisoned")
            .is_some()
    }

    pub fn reviews(&self) -> Vec<ActionAuditLogEntry> {
        self.log.lock().expect("action log poisoned").clone()
    }

    async fn run_gate(&self, review: &ActionReview) -> ActionVerdict {
        let wiring = self
            .wiring
            .lock()
            .expect("action audit wiring poisoned")
            .clone();
        let Some((gate, subject)) = wiring else {
            let reason = Reason::new(
                ReasonCode::Other,
                "no action auditor configured for this registry; effectful tool calls are refused by default",
            );
            return ActionVerdict::block(vec![reason]);
        };
        let subject = &subject;
        let bound_pr = self.pr_binding.number_for(&subject.repo);
        let lease_repo = match review.effect_class {
            EffectClass::Sandbox => crate::pr_binding::normalised_repo(&subject.repo)
                .unwrap_or_else(|| subject.repo.clone()),
            _ => subject.repo.clone(),
        };
        let ctx = ActionContext {
            max_effect: subject.max_effect,
            window: subject.window.as_deref(),
            lease: LeaseContext {
                repo: &lease_repo,
                branch: subject.branch.as_deref(),
                pr: crate::pr_binding::lease_pr(subject.pr, bound_pr),
                environment: subject.environment.as_deref(),
                image: None,
                paths: &subject.paths,
            },
            now: Utc::now(),
            task: &subject.description,
        };
        gate.run_gate(review, &ctx).await
    }

    fn apply_denial_policy(&self, verdict: ActionVerdict) -> ActionVerdict {
        let mut count = self.denials.lock().expect("action denial count poisoned");
        match verdict {
            ActionVerdict::Allow => ActionVerdict::Allow,
            ActionVerdict::Block { mut reasons } => {
                *count += 1;
                if *count < DENIALS_BEFORE_ESCALATION {
                    return ActionVerdict::Block { reasons };
                }
                let detail = format!(
                    "{} denials recorded for this task; halting for review",
                    *count
                );
                reasons.push(Reason::new(ReasonCode::RepeatedDenials, detail));
                ActionVerdict::escalate(reasons)
            }
            ActionVerdict::Escalate { reasons } => {
                *count += 1;
                ActionVerdict::Escalate { reasons }
            }
        }
    }
}

#[async_trait]
impl Hook for ActionAuditHook {
    fn name(&self) -> &str {
        ACTION_AUDIT_HOOK
    }

    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreTool]
    }

    async fn pre_tool(&self, review: &ActionReview) -> HookDecision {
        if !reviews_call(&review.tool, review.effect_class) {
            return HookDecision::Continue;
        }
        let mut review = review.clone();
        review.prior_actions = self.prior.lock().expect("action prior poisoned").clone();
        let verdict = self.run_gate(&review).await;
        let verdict = self.apply_denial_policy(verdict);
        self.log
            .lock()
            .expect("action log poisoned")
            .push(ActionAuditLogEntry {
                review: crate::action_auditor::redact_for_log(&review),
                verdict: verdict.clone(),
            });
        match verdict {
            ActionVerdict::Allow => {
                self.prior
                    .lock()
                    .expect("action prior poisoned")
                    .push(review.effect_class);
                HookDecision::Continue
            }
            ActionVerdict::Block { reasons } => HookDecision::Block { reasons },
            ActionVerdict::Escalate { reasons } => HookDecision::Escalate { reasons },
        }
    }
}
