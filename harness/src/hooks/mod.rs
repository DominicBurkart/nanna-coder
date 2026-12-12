//! Deterministic hooks: handlers bound to events in an agent's life.
//!
//! A [`Hook`] is registered in a [`HookSet`] together with a [`Selector`]
//! naming the subagents it applies to (every subagent unless the allowlist
//! or denylist says otherwise). Three events exist: [`HookEvent::PreSpawn`]
//! before a subagent is spawned, [`HookEvent::PreTool`] before a tool runs
//! and [`HookEvent::PostTool`] after it ran.
//!
//! A hook can only narrow what runs: it answers [`HookDecision::Continue`],
//! [`HookDecision::Block`] or [`HookDecision::Escalate`], never "allow", so
//! no hook can override another hook's refusal. The two auditors are
//! registered as mandatory hooks ([`HookSet::add_mandatory`]): they apply to
//! every subagent, and no repository configuration can scope them out.
//!
//! Repositories declare their own hooks in `.nanna/hooks.toml`, read by
//! [`HooksConfig`].

mod action_audit;
mod command;
mod config;
mod rule;
mod selector;

pub use action_audit::{inspects_content, reviews_call, ActionAuditHook};
pub use command::{
    CommandHook, CommandResult, CommandSpec, ContainerCommandRunner, HookCommandRunner,
};
pub use config::{HooksConfig, HooksError, HOOKS_FILE, MAX_HOOKS_BYTES};
pub use rule::{RuleAction, RuleHook};
pub use selector::{Selector, SelectorError, SelectorSpec, SubagentPattern};

use crate::action_auditor::{ActionDenied, ActionReview};
use crate::auditor::Reason;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;

pub const ACTION_AUDIT_HOOK: &str = "action-audit";

pub const SPAWN_AUDIT_HOOK: &str = "spawn-audit";

pub const CONFIG_REFUSAL_HOOK: &str = "hooks-config";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    PreSpawn,
    PreTool,
    PostTool,
}

impl HookEvent {
    pub const ALL: [HookEvent; 3] = [HookEvent::PreSpawn, HookEvent::PreTool, HookEvent::PostTool];

    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::PreSpawn => "pre_spawn",
            HookEvent::PreTool => "pre_tool",
            HookEvent::PostTool => "post_tool",
        }
    }
}

impl fmt::Display for HookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnEvent<'a> {
    pub subagent: &'a str,
    pub subtask: &'a str,
    pub repo: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolOutcome {
    pub success: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Continue,
    Block { reasons: Vec<Reason> },
    Escalate { reasons: Vec<Reason> },
}

impl HookDecision {
    pub fn is_continue(&self) -> bool {
        matches!(self, HookDecision::Continue)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRecord {
    pub hook: String,
    pub event: HookEvent,
    pub subagent: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookDenial {
    pub hook: String,
    pub denied: ActionDenied,
}

impl HookDenial {
    pub fn reasons(&self) -> &[Reason] {
        self.denied.reasons()
    }

    pub fn is_escalation(&self) -> bool {
        self.denied.is_escalation()
    }
}

impl fmt::Display for HookDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "hook `{}`: {}", self.hook, self.denied)
    }
}

#[async_trait]
pub trait Hook: Send + Sync {
    fn name(&self) -> &str;

    fn events(&self) -> &[HookEvent];

    async fn pre_spawn(&self, _event: &SpawnEvent<'_>) -> HookDecision {
        HookDecision::Continue
    }

    async fn pre_tool(&self, _review: &ActionReview) -> HookDecision {
        HookDecision::Continue
    }

    async fn post_tool(&self, _review: &ActionReview, _outcome: &ToolOutcome) {}

    fn records(&self) -> Vec<HookRecord> {
        Vec::new()
    }
}

#[derive(Clone)]
struct Entry {
    hook: Arc<dyn Hook>,
    selector: Selector,
    mandatory: bool,
}

impl Entry {
    fn applies(&self, event: HookEvent, subagent: &str) -> bool {
        self.hook.events().contains(&event) && (self.mandatory || self.selector.selects(subagent))
    }
}

fn denial(hook: &dyn Hook, decision: HookDecision) -> Option<HookDenial> {
    let denied = match decision {
        HookDecision::Continue => return None,
        HookDecision::Block { reasons } => ActionDenied::Block { reasons },
        HookDecision::Escalate { reasons } => ActionDenied::Escalate { reasons },
    };
    Some(HookDenial {
        hook: hook.name().to_string(),
        denied,
    })
}

/// An ordered set of hooks. Dispatch visits the hooks a repository declares
/// first, in registration order, then the mandatory built-in hooks, and stops
/// at the first one that does not answer [`HookDecision::Continue`]. Cheap
/// deterministic refusals therefore never cost an audit.
///
/// ```
/// use harness::hooks::{HookEvent, HookSet, RuleAction, RuleHook, Selector};
///
/// let mut set = HookSet::new();
/// let hook = RuleHook::builder("no-writes", HookEvent::PreTool, RuleAction::Block)
///     .tools(&["write_file"])
///     .build()
///     .unwrap();
/// set.add(hook, Selector::new(&[] as &[&str], &["reviewer"]).unwrap());
/// assert!(set.has_hooks_for(HookEvent::PreTool));
/// assert!(!set.has_hooks_for(HookEvent::PreSpawn));
/// ```
#[derive(Clone, Default)]
pub struct HookSet {
    entries: Vec<Entry>,
}

impl HookSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, hook: impl Hook + 'static, selector: Selector) {
        self.add_arc(Arc::new(hook), selector);
    }

    pub fn add_arc(&mut self, hook: Arc<dyn Hook>, selector: Selector) {
        self.entries.push(Entry {
            hook,
            selector,
            mandatory: false,
        });
    }

    pub fn add_mandatory(&mut self, hook: Arc<dyn Hook>) {
        self.entries.push(Entry {
            hook,
            selector: Selector::all(),
            mandatory: true,
        });
    }

    pub fn extend(&mut self, other: HookSet) {
        self.entries.extend(other.entries);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn names(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.hook.name()).collect()
    }

    pub fn has_hooks_for(&self, event: HookEvent) -> bool {
        self.entries
            .iter()
            .any(|e| e.hook.events().contains(&event))
    }

    pub fn has_mandatory(&self, event: HookEvent) -> bool {
        self.entries
            .iter()
            .any(|e| e.mandatory && e.hook.events().contains(&event))
    }

    pub fn applicable(&self, event: HookEvent, subagent: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|e| e.applies(event, subagent))
            .map(|e| e.hook.name())
            .collect()
    }

    fn dispatch_order(&self) -> impl Iterator<Item = &Entry> {
        let declared = self.entries.iter().filter(|e| !e.mandatory);
        let mandatory = self.entries.iter().filter(|e| e.mandatory);
        declared.chain(mandatory)
    }

    pub async fn pre_spawn(&self, event: &SpawnEvent<'_>) -> Result<(), HookDenial> {
        for entry in self.dispatch_order() {
            if entry.applies(HookEvent::PreSpawn, event.subagent) {
                let decision = entry.hook.pre_spawn(event).await;
                if let Some(denied) = denial(entry.hook.as_ref(), decision) {
                    return Err(denied);
                }
            }
        }
        Ok(())
    }

    pub async fn pre_tool(&self, review: &ActionReview) -> Result<(), HookDenial> {
        for entry in self.dispatch_order() {
            if entry.applies(HookEvent::PreTool, &review.identity) {
                let decision = entry.hook.pre_tool(review).await;
                if let Some(denied) = denial(entry.hook.as_ref(), decision) {
                    return Err(denied);
                }
            }
        }
        Ok(())
    }

    pub async fn post_tool(&self, review: &ActionReview, outcome: &ToolOutcome) {
        for entry in self.dispatch_order() {
            if entry.applies(HookEvent::PostTool, &review.identity) {
                entry.hook.post_tool(review, outcome).await;
            }
        }
    }

    pub fn records(&self) -> Vec<HookRecord> {
        self.entries.iter().flat_map(|e| e.hook.records()).collect()
    }
}

impl fmt::Debug for HookSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

pub fn reason(hook: &str, detail: impl fmt::Display) -> Reason {
    Reason::new(
        crate::auditor::ReasonCode::Other,
        format!("hook `{hook}`: {detail}"),
    )
}

/// A mandatory hook that refuses every spawn and tool call. A repository whose
/// hook declaration cannot be loaded gets this instead of an empty set.
///
/// ```
/// use harness::hooks::{HookEvent, HookSet, RefuseAllHook};
///
/// let set = HookSet::refusing("`.nanna/hooks.toml` is malformed");
/// assert!(set.has_mandatory(HookEvent::PreTool));
/// assert!(set.has_mandatory(HookEvent::PreSpawn));
/// ```
pub struct RefuseAllHook {
    why: String,
}

impl RefuseAllHook {
    pub fn new(why: impl Into<String>) -> Self {
        Self { why: why.into() }
    }
}

#[async_trait]
impl Hook for RefuseAllHook {
    fn name(&self) -> &str {
        CONFIG_REFUSAL_HOOK
    }

    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreSpawn, HookEvent::PreTool]
    }

    async fn pre_spawn(&self, _event: &SpawnEvent<'_>) -> HookDecision {
        HookDecision::Block {
            reasons: vec![reason(CONFIG_REFUSAL_HOOK, &self.why)],
        }
    }

    async fn pre_tool(&self, _review: &ActionReview) -> HookDecision {
        HookDecision::Block {
            reasons: vec![reason(CONFIG_REFUSAL_HOOK, &self.why)],
        }
    }
}

impl HookSet {
    pub fn refusing(why: impl Into<String>) -> Self {
        let mut set = Self::new();
        set.add_mandatory(Arc::new(RefuseAllHook::new(why)));
        set
    }
}
