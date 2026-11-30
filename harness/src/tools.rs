use crate::action_auditor::{
    ActionAuditLogEntry, ActionContext, ActionDenied, ActionGate, ActionReview, ActionVerdict,
};
use crate::auditor::{Reason, ReasonCode};
use crate::effects::EffectClass;
use crate::escalation::{Escalation, EscalationLog, EscalationSource, Escalator, Severity};
use crate::hub::activity_sink::ActivitySink;
use crate::identity::AgentIdentity;
use crate::leases::LeaseContext;
use crate::policy::RepoPolicy;
use crate::protected::{
    ProtectedConfigError, ProtectedExtras, ProtectedPathViolation, ProtectedPaths,
};
use crate::scope::{
    canonical_root, relative_to, resolve_path, resolve_path_guarded,
    validate_path_within_workspace, DenialReason, PathAccess, PathScope, ScopeDenial, ScopeError,
    UNSCOPED_IDENTITY,
};
use crate::task::TaskId;
use crate::tool_grants::identity_grants_tool;
use async_trait::async_trait;
use chrono::Utc;
use model::types::{FunctionDefinition, JsonSchema, PropertySchema, SchemaType, ToolDefinition};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum ToolError {
    #[error("Invalid arguments: {message}")]
    InvalidArguments { message: String },

    #[error("Execution failed: {message}")]
    ExecutionFailed { message: String },

    #[error("Tool not found: {name}")]
    NotFound { name: String },

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("Path security violation: {message}")]
    PathSecurityViolation { message: String },

    #[error("Scope denial: {0}")]
    ScopeDenied(ScopeDenial),

    #[error("Protected path: {0}")]
    ProtectedPath(ProtectedPathViolation),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Production effects are held for {repo} by incident {escalation_id}: {summary}")]
    ProductionHeld {
        repo: String,
        escalation_id: String,
        summary: String,
    },

    /// The action auditor blocked or escalated an effectful tool call
    /// before it reached the tool.
    #[error("{0}")]
    ActionDenied(ActionDenied),

    #[error("Budget refused the action: {0}")]
    Budget(#[from] crate::budget::BudgetError),
}

pub type ToolResult<T> = Result<T, ToolError>;

#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
    async fn execute(&self, args: Value) -> ToolResult<Value>;
    fn name(&self) -> &str;
    /// The largest blast radius a call to this tool can reach.
    ///
    /// There is deliberately no default: every tool must state its class
    /// explicitly so that policy layers never treat an unclassified tool as
    /// harmless. Tools that can reach several classes (shell runners, for
    /// example) declare the maximum and are treated as that class.
    fn effect_class(&self) -> EffectClass;
}

/// Fixed, per-task context an effectful tool call is reviewed against: which
/// task it belongs to, the calling identity's effect ceiling, the
/// availability window (if any) `Sandbox`/`Production` calls target, and
/// enough of the deployment context to derive coordination leases (see
/// [`LeaseContext`]).
#[derive(Debug, Clone)]
pub struct ActionSubject {
    /// Task the registry's calls belong to.
    pub task_id: TaskId,
    /// Widest effect class the calling identity may reach.
    pub max_effect: EffectClass,
    /// Name of the availability window `Sandbox`/`Production` calls target.
    pub window: Option<String>,
    /// Repository in `owner/name` form.
    pub repo: String,
    /// Branch pushed to, for `Repository`-class calls.
    pub branch: Option<String>,
    /// Pull request deployed, for `Sandbox`-class calls.
    pub pr: Option<u64>,
    /// Environment rolled out to, for `Production`-class calls.
    pub environment: Option<String>,
    /// Path globs the task edits.
    pub paths: Vec<String>,
    /// The task description, shown to the reviewing model as untrusted text.
    pub description: String,
}

pub struct ToolRegistry {
    tools: HashMap<String, Box<dyn Tool>>,
    identity: Option<String>,
    denials: Mutex<Vec<ScopeDenial>>,
    production_hold: Option<ProductionHold>,
    action_gate: Option<Arc<ActionGate>>,
    action_subject: Option<ActionSubject>,
    action_prior: Mutex<Vec<EffectClass>>,
    action_denial_count: Mutex<usize>,
    action_log: Mutex<Vec<ActionAuditLogEntry>>,
    action_escalator: Option<Arc<Escalator>>,
    pr_binding: crate::pr_binding::PrBindingCell,
    tools_unavailable: Vec<crate::exec_capabilities::ToolsUnavailable>,
    activity: Option<Arc<ActivitySink>>,
}

struct ProductionHold {
    log: Arc<EscalationLog>,
    repo: Option<String>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InstalledLayers {
    pub(crate) scope: bool,
    pub(crate) production_hold: bool,
    pub(crate) action_gate: bool,
    pub(crate) action_escalator: bool,
}

#[cfg(test)]
impl InstalledLayers {
    pub(crate) const ALL: Self = Self {
        scope: true,
        production_hold: true,
        action_gate: true,
        action_escalator: true,
    };
}

/// Tools whose reach cannot be confined to path globs. `run_command` hands
/// the model `sh -c` inside the container, so `scope.paths` and
/// `scope.read_paths` cannot apply to it; [`ToolRegistry::scoped_for`] removes
/// these tools for any identity where [`AgentIdentity::restricts_paths`] holds.
pub const PATH_UNSCOPABLE_TOOLS: &[&str] = &["run_command"];

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            identity: None,
            denials: Mutex::new(Vec::new()),
            production_hold: None,
            action_gate: None,
            action_subject: None,
            action_prior: Mutex::new(Vec::new()),
            action_denial_count: Mutex::new(0),
            action_log: Mutex::new(Vec::new()),
            action_escalator: None,
            pr_binding: crate::pr_binding::PrBindingCell::new(),
            tools_unavailable: Vec::new(),
            activity: None,
        }
    }

    pub(crate) fn pr_binding(&self) -> crate::pr_binding::PrBindingCell {
        self.pr_binding.clone()
    }

    /// Attach an action-review gate: every subsequent call to a tool whose
    /// [`Tool::effect_class`] is at least [`EffectClass::Repository`] is
    /// reviewed through `gate` under `subject` before it runs. Without a
    /// gate, every such call is refused by default (see [`Self::execute`]),
    /// so attaching one is how a caller opts a registry in rather than how
    /// it opts one out.
    pub fn with_action_gate(mut self, gate: Arc<ActionGate>, subject: ActionSubject) -> Self {
        self.action_gate = Some(gate);
        self.action_subject = Some(subject);
        self
    }

    /// Deliver every [`ActionDenied::Escalate`] this registry returns to
    /// `escalator` as a `blocked` auditor escalation, so a human hears of
    /// the halt. A delivery failure is logged and never changes the denial.
    pub fn with_action_escalator(mut self, escalator: Arc<Escalator>) -> Self {
        self.action_escalator = Some(escalator);
        self
    }

    /// Log every call of a registered tool, once its outcome is known, to `sink`: the tool's
    /// registered name, the names its own schema declares and the kind and length of each
    /// value, never a value. A call of an unregistered name is never logged, and a failed
    /// append never changes a result.
    pub fn with_activity_sink(mut self, sink: Arc<ActivitySink>) -> Self {
        self.activity = Some(sink);
        self
    }

    fn log_activity(&self, tool: &dyn Tool, args: Option<Value>, result: &ToolResult<Value>) {
        if let (Some(sink), Some(args)) = (&self.activity, args) {
            let properties = tool.definition().function.parameters.properties;
            let names: Vec<String> = properties.unwrap_or_default().into_keys().collect();
            let known: Vec<&str> = names.iter().map(String::as_str).collect();
            sink.record(tool.name(), &args, &known, result.is_ok());
        }
    }

    #[cfg(test)]
    pub(crate) fn installed_layers(&self) -> InstalledLayers {
        InstalledLayers {
            scope: self.identity.is_some(),
            production_hold: self.production_hold.is_some(),
            action_gate: self.action_gate.is_some() && self.action_subject.is_some(),
            action_escalator: self.action_escalator.is_some(),
        }
    }

    /// Every action review recorded so far for this registry's task, in
    /// call order.
    pub fn action_reviews(&self) -> Vec<ActionAuditLogEntry> {
        self.action_log.lock().expect("action log poisoned").clone()
    }

    /// Keep only the tools `identity` may call: those whose name matches a
    /// `scope.tools` pattern and whose effect class is at most
    /// `scope.max_effect`. Everything else is dropped, so it never appears in
    /// the definitions sent to the model. Calls to dropped or unknown tools
    /// are refused with [`ToolError::ScopeDenied`] and recorded.
    ///
    /// A tool in [`PATH_UNSCOPABLE_TOOLS`] is also dropped when the identity
    /// restricts paths, because path globs cannot be applied to a shell.
    ///
    /// ```
    /// use harness::effects::EffectClass;
    /// use harness::identity::AgentIdentity;
    /// use harness::tools::create_tool_registry;
    ///
    /// let toml = r#"
    /// [identity]
    /// name = "reader"
    /// description = "Reads code."
    /// loop = "inner"
    /// model = "gemma4:e4b"
    /// system_prompt = { inline = "Read." }
    ///
    /// [scope]
    /// repos = []
    /// paths = []
    /// max_effect = "workspace"
    /// tools = ["read_file", "write_file", "github_*"]
    ///
    /// [limits]
    /// max_iterations = 10
    /// max_wall_clock_secs = 60
    /// max_concurrent = 1
    /// "#;
    /// let identity = AgentIdentity::from_toml_str(toml, "reader.toml").unwrap();
    /// let scoped = create_tool_registry(std::path::Path::new(".")).scoped_for(&identity);
    ///
    /// let mut names = scoped.list_tools();
    /// names.sort_unstable();
    /// assert_eq!(names, vec!["edit_file", "read_file", "write_file"]);
    /// assert_eq!(scoped.identity(), Some("reader"));
    /// assert!(scoped.get_tool("github_pr_status").is_none(), "repository class exceeds the ceiling");
    /// assert!(scoped.get_tool("search").is_none(), "not named in scope.tools");
    /// assert_eq!(scoped.denial_count(), 0);
    /// ```
    pub fn scoped_for(mut self, identity: &AgentIdentity) -> Self {
        let restricted = identity.restricts_paths();
        let keep = |name: &String, tool: &mut Box<dyn Tool>| {
            identity_grants_tool(identity, name)
                && identity.allows_effect(tool.effect_class())
                && !(restricted && PATH_UNSCOPABLE_TOOLS.contains(&name.as_str()))
        };
        self.tools.retain(keep);
        self.identity = Some(identity.name().to_string());
        self
    }

    /// Fail closed for a task that carries no identity: keep only tools whose
    /// effect class is [`EffectClass::None`] and attribute every refused call
    /// to [`crate::scope::UNSCOPED_IDENTITY`], so a call to an effectful tool
    /// is denied and recorded instead of executing.
    ///
    /// ```
    /// use harness::tools::create_tool_registry;
    ///
    /// let registry = create_tool_registry(std::path::Path::new(".")).read_only_unscoped();
    /// assert!(registry.get_tool("read_file").is_some());
    /// assert!(registry.get_tool("write_file").is_none());
    /// assert_eq!(registry.identity(), Some(harness::scope::UNSCOPED_IDENTITY));
    /// ```
    pub fn read_only_unscoped(mut self) -> Self {
        self.retain_at_most(EffectClass::None);
        self.identity = Some(crate::scope::UNSCOPED_IDENTITY.to_string());
        self
    }

    /// Name of the identity this registry is scoped to, if any.
    pub fn identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }

    /// Every call refused so far, in order.
    pub fn denials(&self) -> Vec<ScopeDenial> {
        self.denials.lock().expect("denial log poisoned").clone()
    }

    /// Number of refused calls, for escalation on repeats.
    pub fn denial_count(&self) -> usize {
        self.denials.lock().expect("denial log poisoned").len()
    }

    fn record(&self, denial: ScopeDenial) {
        let mut log = self.denials.lock().expect("denial log poisoned");
        log.push(denial);
    }

    /// Refuse every `Production`-class call while `log` holds an incident
    /// for `repo`, or for any repository when `repo` is `None`.
    pub fn with_production_hold(mut self, log: Arc<EscalationLog>, repo: Option<String>) -> Self {
        self.production_hold = Some(ProductionHold { log, repo });
        self
    }

    pub fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.name().to_string();
        for entry in &mut self.tools_unavailable {
            entry.tools.retain(|t| *t != name);
        }
        self.tools_unavailable
            .retain(|entry| !entry.tools.is_empty());
        self.tools.insert(name, tool);
    }

    pub fn tools_unavailable(&self) -> &[crate::exec_capabilities::ToolsUnavailable] {
        &self.tools_unavailable
    }

    pub fn register_exec_capabilities(
        &mut self,
        workspace_root: &std::path::Path,
        identity: &AgentIdentity,
        env: &crate::exec_capabilities::Environment,
    ) {
        let plan = crate::exec_capabilities::plan(identity, workspace_root, env);
        if !plan.granted.is_empty() {
            if let Some(config) = crate::exec_sandbox::SandboxConfig::from_environment(env) {
                let sandbox = std::sync::Arc::new(crate::exec_sandbox::SandboxedCargo::new(
                    config,
                    workspace_root.to_path_buf(),
                ));
                for name in plan.granted {
                    if let Some(verb) = CargoVerb::from_tool(name) {
                        self.register(Box::new(SandboxedCargoTool::new(
                            verb,
                            std::sync::Arc::clone(&sandbox),
                        )));
                    }
                }
            }
        }
        self.tools_unavailable.extend(plan.unavailable);
    }

    pub fn get_tool(&self, name: &str) -> Option<&dyn Tool> {
        self.tools.get(name).map(|t| t.as_ref())
    }

    pub fn list_tools(&self) -> Vec<&str> {
        self.tools.keys().map(|s| s.as_str()).collect()
    }

    pub fn get_definitions(&self) -> Vec<ToolDefinition> {
        self.tools.values().map(|tool| tool.definition()).collect()
    }

    /// Dispatch `name(args)`. Checks run in a fixed order, each before the
    /// next can have any effect: the tool must be registered (scoped
    /// registries drop tools outside the identity's scope, and a missing
    /// tool is a [`ToolError::ScopeDenied`] or [`ToolError::NotFound`]);
    /// then a `Production` call is refused while an incident holds
    /// production ([`ToolError::ProductionHeld`]); then a call at or above
    /// [`EffectClass::Repository`] is reviewed by the action auditor
    /// ([`ToolError::ActionDenied`]); only then does the tool run. A call
    /// refused earlier never reaches the auditor, so it neither costs a
    /// review nor counts towards the three-denial escalation. This is the
    /// only chokepoint tool calls pass through, so the review is structural
    /// rather than something each `Tool` implementation must remember.
    /// `run_command` is also reviewed, whatever its effect class, and is
    /// refused when no gate is attached; other calls below `Repository`
    /// reach the tool with no action review.
    pub async fn execute(&self, name: &str, args: Value) -> ToolResult<Value> {
        let outcome = match (self.tools.get(name), &self.identity) {
            (Some(tool), _) => {
                let class = tool.effect_class();
                let kept = self.activity.is_some().then(|| args.clone());
                let result = self.run_reviewed(name, tool.as_ref(), class, args).await;
                self.log_activity(tool.as_ref(), kept, &result);
                result
            }
            (None, Some(identity)) => Err(ToolError::ScopeDenied(ScopeDenial {
                identity: identity.clone(),
                tool: name.to_string(),
                reason: DenialReason::ToolNotInScope,
            })),
            (None, None) => Err(ToolError::NotFound {
                name: name.to_string(),
            }),
        };
        match &outcome {
            Err(ToolError::ScopeDenied(denial)) => self.record(denial.clone()),
            Err(ToolError::ProtectedPath(violation)) => {
                let mut denial = ScopeDenial::protected(name, violation);
                if let Some(identity) = &self.identity {
                    denial.identity = identity.clone();
                }
                self.record(denial);
            }
            _ => {}
        }
        outcome
    }

    async fn run_reviewed(
        &self,
        name: &str,
        tool: &dyn Tool,
        class: EffectClass,
        args: Value,
    ) -> ToolResult<Value> {
        self.check_production_hold(class)?;
        if class >= EffectClass::Repository || self.inspects_content(name) {
            if let Err(denied) = self.review_action(name, &args, class).await {
                if denied.is_escalation() {
                    self.escalate_denial(name, &denied).await;
                }
                return Err(ToolError::ActionDenied(denied));
            }
        }
        let result = tool.execute(args).await;
        if let Err(ToolError::ActionDenied(denied)) = &result {
            if denied.is_escalation() {
                self.escalate_denial(name, denied).await;
            }
        }
        result
    }

    fn check_production_hold(&self, class: EffectClass) -> ToolResult<()> {
        if class != EffectClass::Production {
            return Ok(());
        }
        let Some(gate) = &self.production_hold else {
            return Ok(());
        };
        match gate.log.production_hold(gate.repo.as_deref()) {
            Some(hold) => Err(ToolError::ProductionHeld {
                repo: hold.repo,
                escalation_id: hold.escalation_id,
                summary: hold.summary,
            }),
            None => Ok(()),
        }
    }

    /// Review one effectful call: consult [`Self::action_gate`] under
    /// [`Self::action_subject`] when both are configured, else refuse by
    /// default (fail closed, never silently allow an unreviewed effectful
    /// action). Every review, allowed or not, is appended to
    /// [`Self::action_reviews`]. The third denial in this registry's task
    /// is upgraded to [`ActionDenied::Escalate`] regardless of what the
    /// auditor itself returned.
    async fn review_action(
        &self,
        name: &str,
        args: &Value,
        class: EffectClass,
    ) -> Result<(), ActionDenied> {
        let identity = self
            .identity
            .clone()
            .unwrap_or_else(|| UNSCOPED_IDENTITY.to_string());
        let task_id = self
            .action_subject
            .as_ref()
            .map(|subject| subject.task_id.clone())
            .unwrap_or_else(|| TaskId(UNSCOPED_IDENTITY.to_string()));
        let review = ActionReview {
            identity,
            task_id,
            tool: name.to_string(),
            args: args.clone(),
            effect_class: class,
            prior_actions: self
                .action_prior
                .lock()
                .expect("action prior poisoned")
                .clone(),
        };
        let bound_pr = self
            .action_subject
            .as_ref()
            .and_then(|subject| self.pr_binding.number_for(&subject.repo));
        let verdict = match (&self.action_gate, &self.action_subject) {
            (Some(gate), Some(subject)) => {
                let lease_repo = match class {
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
                gate.run_gate(&review, &ctx).await
            }
            _ => {
                let reason = Reason::new(
                    ReasonCode::Other,
                    "no action auditor configured for this registry; effectful tool calls are refused by default",
                );
                ActionVerdict::block(vec![reason])
            }
        };
        let verdict = self.apply_denial_policy(verdict);
        self.action_log
            .lock()
            .expect("action log poisoned")
            .push(ActionAuditLogEntry {
                review: crate::action_auditor::redact_for_log(&review),
                verdict: verdict.clone(),
            });
        match verdict {
            ActionVerdict::Allow => {
                self.action_prior
                    .lock()
                    .expect("action prior poisoned")
                    .push(class);
                Ok(())
            }
            ActionVerdict::Block { reasons } => Err(ActionDenied::Block { reasons }),
            ActionVerdict::Escalate { reasons } => Err(ActionDenied::Escalate { reasons }),
        }
    }

    fn inspects_content(&self, name: &str) -> bool {
        name == crate::action_auditor::RUN_COMMAND_TOOL
            || name == crate::verify::VERIFIER_TOOL
            || crate::action_auditor::is_message_tool(name)
    }

    async fn escalate_denial(&self, tool: &str, denied: &ActionDenied) {
        let Some(escalator) = &self.action_escalator else {
            return;
        };
        let identity = self
            .identity
            .clone()
            .unwrap_or_else(|| UNSCOPED_IDENTITY.to_string());
        let (repo, task_id) = match &self.action_subject {
            Some(subject) => (subject.repo.clone(), subject.task_id.clone()),
            None => (
                UNSCOPED_IDENTITY.to_string(),
                TaskId(UNSCOPED_IDENTITY.to_string()),
            ),
        };
        let mut evidence = vec![format!(
            "tool `{tool}` was refused for identity `{identity}`"
        )];
        evidence.extend(denied.reasons().iter().map(ToString::to_string));
        let escalation = Escalation::new(
            Severity::Blocked,
            EscalationSource::Auditor,
            repo,
            format!("action auditor escalated `{tool}`"),
        )
        .with_task(task_id)
        .with_identity(identity)
        .with_evidence(evidence)
        .with_suggested_action(
            "Read action_audit in the task result, then re-scope the identity or complete the action by hand; the task is halted until then.",
        );
        if let Err(e) = escalator.escalate(escalation).await {
            tracing::warn!(error = %e, tool, "action escalation delivery failed");
        }
    }

    /// Count a `Block`/`Escalate` verdict against this task and upgrade the
    /// third one to `Escalate` (a `RepeatedDenials` reason is appended so
    /// the upgrade is visible in [`Self::action_reviews`], not just in the
    /// [`ActionDenied`] returned to the caller).
    fn apply_denial_policy(&self, verdict: ActionVerdict) -> ActionVerdict {
        match verdict {
            ActionVerdict::Allow => ActionVerdict::Allow,
            ActionVerdict::Block { mut reasons } => {
                let mut count = self
                    .action_denial_count
                    .lock()
                    .expect("action denial count poisoned");
                *count += 1;
                if *count < 3 {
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
                *self
                    .action_denial_count
                    .lock()
                    .expect("action denial count poisoned") += 1;
                ActionVerdict::Escalate { reasons }
            }
        }
    }

    /// Effect class declared by the named tool, or `None` when no such tool
    /// is registered.
    ///
    /// ```
    /// use harness::effects::EffectClass;
    /// use harness::tools::create_tool_registry;
    ///
    /// let registry = create_tool_registry(std::path::Path::new("."));
    /// assert_eq!(registry.effect_class_of("read_file"), Some(EffectClass::None));
    /// assert_eq!(registry.effect_class_of("write_file"), Some(EffectClass::Workspace));
    /// assert_eq!(registry.effect_class_of("no_such_tool"), None);
    /// ```
    pub fn effect_class_of(&self, name: &str) -> Option<EffectClass> {
        self.tools.get(name).map(|tool| tool.effect_class())
    }

    fn tools_where(&self, keep: &dyn Fn(EffectClass) -> bool) -> Vec<&dyn Tool> {
        let candidates = self.tools.values().map(|tool| tool.as_ref());
        let mut selected: Vec<_> = candidates.filter(|t| keep(t.effect_class())).collect();
        selected.sort_by(|a, b| a.name().cmp(b.name()));
        selected
    }

    /// Every tool whose effect class is at most `ceiling`, sorted by name.
    ///
    /// ```
    /// use harness::effects::EffectClass;
    /// use harness::tools::create_tool_registry;
    ///
    /// let registry = create_tool_registry(std::path::Path::new("."));
    /// let allowed: Vec<&str> = registry
    ///     .at_most(EffectClass::Workspace)
    ///     .iter()
    ///     .map(|tool| tool.name())
    ///     .collect();
    /// assert!(allowed.contains(&"read_file"));
    /// assert!(allowed.contains(&"write_file"));
    /// assert!(!allowed.contains(&"github_pr_status"));
    ///
    /// let read_only = registry.at_most(EffectClass::None);
    /// assert!(read_only.iter().all(|tool| tool.effect_class() == EffectClass::None));
    /// ```
    pub fn at_most(&self, ceiling: EffectClass) -> Vec<&dyn Tool> {
        self.tools_where(&|class| class <= ceiling)
    }

    /// Every tool declaring exactly `class`, sorted by name.
    ///
    /// ```
    /// use harness::effects::EffectClass;
    /// use harness::tools::create_tool_registry;
    ///
    /// let registry = create_tool_registry(std::path::Path::new("."));
    /// let names: Vec<&str> = registry
    ///     .with_class(EffectClass::Repository)
    ///     .iter()
    ///     .map(|tool| tool.name())
    ///     .collect();
    /// assert_eq!(names, vec!["github_pr_status"]);
    /// assert!(registry.with_class(EffectClass::Production).is_empty());
    /// ```
    pub fn with_class(&self, class: EffectClass) -> Vec<&dyn Tool> {
        self.tools_where(&|candidate| candidate == class)
    }

    /// Tool names grouped by effect class. Every class is present as a key,
    /// with an empty list for classes no registered tool declares.
    ///
    /// ```
    /// use harness::effects::EffectClass;
    /// use harness::tools::create_tool_registry;
    ///
    /// let registry = create_tool_registry(std::path::Path::new("."));
    /// let grouped = registry.by_class();
    /// assert_eq!(grouped.len(), EffectClass::ALL.len());
    /// assert_eq!(
    ///     grouped[&EffectClass::Workspace],
    ///     vec!["edit_file", "insert_line", "write_file"]
    /// );
    /// assert!(grouped[&EffectClass::Ci].is_empty());
    /// ```
    pub fn by_class(&self) -> BTreeMap<EffectClass, Vec<&str>> {
        EffectClass::ALL
            .into_iter()
            .map(|class| {
                let names = self
                    .with_class(class)
                    .into_iter()
                    .map(|tool| tool.name())
                    .collect();
                (class, names)
            })
            .collect()
    }

    /// Drop every tool whose effect class exceeds `ceiling`, leaving a
    /// registry that can only produce effects at or below that class.
    ///
    /// ```
    /// use harness::effects::EffectClass;
    /// use harness::tools::create_tool_registry;
    ///
    /// let mut registry = create_tool_registry(std::path::Path::new("."));
    /// registry.retain_at_most(EffectClass::None);
    /// assert!(registry.get_tool("read_file").is_some());
    /// assert!(registry.get_tool("write_file").is_none());
    /// assert!(registry.get_tool("github_pr_status").is_none());
    /// ```
    pub fn retain_at_most(&mut self, ceiling: EffectClass) {
        self.tools.retain(|_, tool| tool.effect_class() <= ceiling);
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

pub struct EchoTool;

impl EchoTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for EchoTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "echo".to_string(),
                description: "Echo back the provided message".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "message".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some("The message to echo back".to_string()),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec!["message".to_string()]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments {
                message: "Missing or invalid 'message' parameter".to_string(),
            })?;

        Ok(json!({
            "echoed": message,
            "timestamp": chrono::Utc::now().to_rfc3339()
        }))
    }

    fn name(&self) -> &str {
        "echo"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::None
    }
}

pub struct CalculatorTool;

impl CalculatorTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for CalculatorTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for CalculatorTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "calculate".to_string(),
                description: "Perform basic arithmetic calculations".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "operation".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "The operation: add, subtract, multiply, divide".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "a".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Number,
                                description: Some("First number".to_string()),
                                items: None,
                            },
                        );
                        props.insert(
                            "b".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Number,
                                description: Some("Second number".to_string()),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec![
                        "operation".to_string(),
                        "a".to_string(),
                        "b".to_string(),
                    ]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let operation = args
            .get("operation")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments {
                message: "Missing or invalid 'operation' parameter".to_string(),
            })?;

        let a =
            args.get("a")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidArguments {
                    message: "Missing or invalid 'a' parameter".to_string(),
                })?;

        let b =
            args.get("b")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ToolError::InvalidArguments {
                    message: "Missing or invalid 'b' parameter".to_string(),
                })?;

        let result = match operation {
            "add" => a + b,
            "subtract" => a - b,
            "multiply" => a * b,
            "divide" => {
                if b == 0.0 {
                    return Err(ToolError::ExecutionFailed {
                        message: "Division by zero".to_string(),
                    });
                }
                a / b
            }
            _ => {
                return Err(ToolError::InvalidArguments {
                    message: format!("Unknown operation: {}", operation),
                });
            }
        };

        Ok(json!({
            "operation": operation,
            "operands": [a, b],
            "result": result
        }))
    }

    fn name(&self) -> &str {
        "calculate"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::None
    }
}

pub struct ReadFileTool {
    workspace_root: PathBuf,
    scope: Option<PathScope>,
}

impl ReadFileTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::scoped(workspace_root, None)
    }

    /// A reader that, when `scope` is present, refuses files outside the
    /// identity's `scope.read_paths`.
    pub fn scoped(workspace_root: PathBuf, scope: Option<PathScope>) -> Self {
        Self {
            workspace_root,
            scope,
        }
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "read_file".to_string(),
                description:
                    "Read a file. The result is a header naming the lines shown, then the file's own text without line numbers."
                        .to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "path".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Path to the file (relative to workspace root)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "start_line".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Integer,
                                description: Some(
                                    "Starting line number (1-indexed, optional)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "end_line".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Integer,
                                description: Some(
                                    "Ending line number (inclusive, optional)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec!["path".to_string()]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let path_str = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
            ToolError::InvalidArguments {
                message: "Missing or invalid 'path' parameter".to_string(),
            }
        })?;

        let path = Path::new(path_str);
        let scope = self.scope.as_ref();
        let root = &self.workspace_root;
        let safe_path = resolve_path(scope, "read_file", PathAccess::Read, path, root)?;

        let content = std::fs::read_to_string(&safe_path)?;
        let lines: Vec<&str> = content.lines().collect();

        let start = args
            .get("start_line")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).saturating_sub(1))
            .unwrap_or(0);

        let end = args
            .get("end_line")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(lines.len());

        let selected_lines: Vec<String> = lines
            .iter()
            .enumerate()
            .skip(start)
            .take(end.saturating_sub(start))
            .map(|(i, line)| format!("{:>6}  {}", i + 1, line))
            .collect();

        Ok(json!({
            "path": path_str,
            "content": selected_lines.join("\n"),
            "total_lines": lines.len(),
            "lines_shown": selected_lines.len()
        }))
    }

    fn name(&self) -> &str {
        "read_file"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::None
    }
}

pub struct WriteFileTool {
    workspace_root: PathBuf,
    scope: Option<PathScope>,
    protected: ProtectedPaths,
}

impl WriteFileTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::scoped(workspace_root, None)
    }

    /// A writer that, when `scope` is present, refuses paths outside the
    /// identity's `scope.paths`, and always refuses
    /// [`ProtectedPaths::for_repo`] of the workspace.
    pub fn scoped(workspace_root: PathBuf, scope: Option<PathScope>) -> Self {
        let protected = ProtectedPaths::for_repo(&workspace_root);
        Self::guarded(workspace_root, scope, protected)
    }

    /// [`WriteFileTool::scoped`] with an explicit protected set.
    pub fn guarded(
        workspace_root: PathBuf,
        scope: Option<PathScope>,
        protected: ProtectedPaths,
    ) -> Self {
        Self {
            workspace_root,
            scope,
            protected,
        }
    }

    const SHRINK_GUARD_ABOVE_LINES: usize = 20;

    fn line_count(bytes: &[u8]) -> usize {
        let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
        newlines + usize::from(bytes.last().is_some_and(|byte| *byte != b'\n'))
    }

    fn check_replacement(
        target: &Path,
        shown: &str,
        content: &str,
        overwrite: bool,
    ) -> ToolResult<()> {
        if !overwrite {
            return Err(invalid(&format!(
                "{shown} already exists. Nothing was written. To change part of it, call \
                 edit_file with old_string, new_string and `line`. overwrite=true replaces \
                 the whole file with content, so pass it only when content is the complete \
                 new file."
            )));
        }
        let old = Self::line_count(&std::fs::read(target)?);
        let new = Self::line_count(content.as_bytes());
        if old > Self::SHRINK_GUARD_ABOVE_LINES && new.saturating_mul(2) < old {
            return Err(invalid(&format!(
                "{shown} has {old} lines and content has {new} lines, fewer than half as \
                 many. Nothing was written: overwrite=true does not allow this, because \
                 content looks like only part of the file. To change part of it, call \
                 edit_file with old_string, new_string and `line`."
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "write_file".to_string(),
                description: "Create a file with the given content. An existing file is refused unless overwrite=true, which replaces the whole file; to change part of a file call edit_file with `line`. Even with overwrite=true, a file of more than 20 lines cannot be replaced by content with fewer than half as many lines.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "path".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some("Path to the file (relative to workspace root)".to_string()),
                                items: None,
                            },
                        );
                        props.insert(
                            "content".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some("Content to write to the file".to_string()),
                                items: None,
                            },
                        );
                        props.insert(
                            "overwrite".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Boolean,
                                description: Some(
                                    "Set to true only to replace the whole of an existing file with content (default false)"
                                        .to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec!["path".to_string(), "content".to_string()]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let path_str = args.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
            ToolError::InvalidArguments {
                message: "Missing or invalid 'path' parameter".to_string(),
            }
        })?;

        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments {
                message: "Missing or invalid 'content' parameter".to_string(),
            })?;

        let overwrite = match args.get("overwrite") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(invalid(
                    "'overwrite' must be a JSON boolean, true or false. Nothing was written.",
                ))
            }
        };

        let path = Path::new(path_str);
        let scope = self.scope.as_ref();
        let root = &self.workspace_root;
        let protected = &self.protected;
        let safe_path = resolve_write_target(scope, protected, "write_file", path, root)?;

        if let Some(parent) = safe_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let existed = safe_path.exists();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&safe_path)?;
        reject_hardlinked(&file, path)?;
        if existed {
            Self::check_replacement(&safe_path, path_str, content, overwrite)?;
        }
        file.set_len(0)?;
        std::io::Write::write_all(&mut file, content.as_bytes())?;

        Ok(json!({
            "path": path_str,
            "bytes_written": content.len(),
            "success": true
        }))
    }

    fn name(&self) -> &str {
        "write_file"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }
}

const MAX_EDIT_FILE_BYTES: u64 = 8 * 1024 * 1024;
const EDIT_HINT_LINE_CHARS: usize = 80;
const EDIT_HINT_MAX_LINES: usize = 5;
const EDIT_LISTED_STARTS: usize = 20;

fn resolve_write_target(
    scope: Option<&PathScope>,
    protected: &ProtectedPaths,
    tool: &str,
    path: &Path,
    workspace_root: &Path,
) -> ToolResult<PathBuf> {
    resolve_path_guarded(
        scope,
        protected,
        tool,
        PathAccess::Write,
        path,
        workspace_root,
    )
}

fn reject_hardlinked(file: &std::fs::File, path: &Path) -> ToolResult<()> {
    if crate::protected::is_hardlinked(&file.metadata()?) {
        return Err(ToolError::ProtectedPath(
            crate::protected::hardlink_violation(path),
        ));
    }
    Ok(())
}

fn invalid(message: &str) -> ToolError {
    ToolError::InvalidArguments {
        message: message.to_string(),
    }
}

fn too_large(tool: &str, path: &str) -> ToolError {
    invalid(&format!(
        "{path} is too large for {tool} (limit {} MiB).",
        MAX_EDIT_FILE_BYTES / (1024 * 1024)
    ))
}

fn open_text_for_edit(
    tool: &str,
    shown: &str,
    safe_path: &Path,
) -> ToolResult<(std::fs::File, String)> {
    match std::fs::metadata(safe_path) {
        Ok(meta) if meta.is_file() => {
            if meta.len() > MAX_EDIT_FILE_BYTES {
                return Err(too_large(tool, shown));
            }
        }
        Ok(_) => {
            return Err(invalid(&format!(
                "{shown} is not a file. {tool} only edits existing files."
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(invalid(&format!(
                "{shown} does not exist. {tool} only edits existing files; \
                 use write_file to create a new file."
            )))
        }
        Err(e) => return Err(e.into()),
    }

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(safe_path)?;
    reject_hardlinked(&file, Path::new(shown))?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok((file, text)),
        _ => Err(invalid(&format!(
            "{shown} is a binary file or not valid UTF-8 text; {tool} cannot edit it."
        ))),
    }
}

fn replace_contents(file: &mut std::fs::File, text: &str) -> ToolResult<()> {
    std::io::Seek::seek(file, std::io::SeekFrom::Start(0))?;
    file.set_len(0)?;
    std::io::Write::write_all(file, text.as_bytes())?;
    Ok(())
}

fn uses_crlf(content: &str) -> bool {
    content.contains("\r\n") && !content.replace("\r\n", "").contains('\n')
}

fn to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

const QUOTED_CHAR_LITERALS: [&str; 3] = [r"'\n'", r#"'"'"#, r#"'\"'"#];

fn has_stray_escaped_newline(text: &str) -> bool {
    if text.contains('\n') {
        return false;
    }
    let mut quoted = false;
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        let literal = QUOTED_CHAR_LITERALS
            .iter()
            .find(|literal| !quoted && text[at..].starts_with(*literal));
        if let Some(literal) = literal {
            chars.nth(literal.len() - 2);
            continue;
        }
        match c {
            '"' => quoted = !quoted,
            '\\' => {
                let escaped = chars.next();
                if !quoted && matches!(escaped, Some((_, 'n'))) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn literal_newline(key: &str) -> ToolError {
    invalid(&format!(
        "{key} contains a literal backslash-n (the two characters \\ and n) outside a quoted \
         string and no real line break, so it would be written into the file as text. Nothing was \
         written. Send real line breaks in {key}."
    ))
}

fn line_list(lines: &[usize]) -> String {
    lines
        .iter()
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn without_line_number(line: &str) -> Option<&str> {
    let numbered = line.trim_start_matches(' ');
    let rest = numbered.trim_start_matches(|c: char| c.is_ascii_digit());
    if rest.len() == numbered.len() {
        return None;
    }
    rest.strip_prefix("  ")
}

fn first_filled_line(text: &str) -> Option<&str> {
    text.lines().find(|line| !line.trim().is_empty())
}

fn lines_containing(content: &str, needle: &str) -> Vec<usize> {
    content
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(needle))
        .map(|(i, _)| i + 1)
        .take(EDIT_HINT_MAX_LINES)
        .collect()
}

fn copy_mistake_message(path: &str, content: &str, old_string: &str) -> Option<String> {
    let raw = first_filled_line(old_string)?.trim();
    if content.contains(raw) {
        return None;
    }
    let unescaped = old_string.replace("\\\"", "\"").replace("\\n", "\n");
    [(true, false), (false, true), (true, true)]
        .into_iter()
        .find_map(|(numbers, escapes)| {
            if escapes && unescaped == old_string {
                return None;
            }
            let text = if escapes { &unescaped } else { old_string };
            let mut line = first_filled_line(text)?;
            if numbers {
                line = without_line_number(line)?;
            }
            let wanted = line.trim();
            if wanted.is_empty() {
                return None;
            }
            let hits = lines_containing(content, wanted);
            if hits.is_empty() {
                return None;
            }
            let mut found = Vec::new();
            if numbers {
                found.push("read_file line numbers");
            }
            if escapes {
                found.push(r#"literal \" or \n escapes"#);
            }
            let shown: String = content
                .lines()
                .nth(hits[0] - 1)?
                .chars()
                .take(EDIT_HINT_LINE_CHARS)
                .collect();
            let choose = if hits.len() > 1 {
                " If the corrected old_string matches more than once, pass `line`."
            } else {
                ""
            };
            Some(format!(
                "old_string matched 0 times in {path}. It contains {} that are not in the file. \
                 Send the file's own characters in old_string, and correct new_string the same way. \
                 Corrected first line:\n{shown}\nIt appears at {}.{choose}",
                found.join(" and "),
                line_list(&hits)
            ))
        })
}

fn no_match_message(path: &str, content: &str, old_string: &str) -> String {
    if let Some(message) = copy_mistake_message(path, content, old_string) {
        return message;
    }
    let mut message = format!(
        "old_string matched 0 times in {path}. Call read_file on this path and copy the text \
         exactly, including indentation and blank lines."
    );
    let first = old_string
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return message;
    }
    let shown: String = first.chars().take(EDIT_HINT_LINE_CHARS).collect();
    let hits = lines_containing(content, first);
    if hits.is_empty() {
        message.push_str(&format!(
            " The first line of old_string `{shown}` does not appear in the file."
        ));
    } else {
        message.push_str(&format!(
            " The first line of old_string `{shown}` appears at {}; only the rest or the indentation differs.",
            line_list(&hits)
        ));
    }
    message
}

fn start_lines(content: &str, positions: &[usize]) -> String {
    let mut lines: Vec<usize> = Vec::new();
    let mut line = 1;
    let mut counted = 0;
    for &position in positions {
        line += content[counted..position].matches('\n').count();
        counted = position;
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
    let noun = if lines.len() == 1 { "line" } else { "lines" };
    let listed: Vec<String> = lines
        .iter()
        .take(EDIT_LISTED_STARTS)
        .map(ToString::to_string)
        .collect();
    let mut text = format!("starting at {noun} {}", listed.join(", "));
    if lines.len() > listed.len() {
        text.push_str(&format!(" and {} more", lines.len() - listed.len()));
    }
    text
}

fn multiple_match_message(path: &str, content: &str, positions: &[usize]) -> String {
    format!(
        "old_string matched {} times in {path}, {}. Pass `line` with the start line of the one to \
         change, add more surrounding lines to old_string, or set replace_all to true to change \
         every match. Call read_file to see which one you mean.",
        positions.len(),
        start_lines(content, positions)
    )
}

fn starts_on_line(content: &str, old: &str, line: usize) -> Vec<usize> {
    let mut ends = content.match_indices('\n').map(|(i, _)| i);
    let start = match line {
        1 => 0,
        _ => match ends.nth(line - 2) {
            Some(end) => end + 1,
            None => return Vec::new(),
        },
    };
    let end = ends.next().unwrap_or(content.len());
    let mut found = Vec::new();
    let mut from = start;
    while let Some(offset) = content[from..].find(old) {
        let position = from + offset;
        if position > end {
            break;
        }
        found.push(position);
        let step = content[position..].chars().next().map_or(0, char::len_utf8);
        if step == 0 {
            break;
        }
        from = position + step;
    }
    found
}

fn position_on_line(
    path: &str,
    content: &str,
    old: &str,
    positions: &[usize],
    line: usize,
) -> ToolResult<usize> {
    match starts_on_line(content, old, line)[..] {
        [position] => Ok(position),
        [] => Err(invalid(&format!(
            "no occurrence of old_string starts on line {line} in {path}. It occurs {}. \
             Pass one of those as `line`.",
            start_lines(content, positions)
        ))),
        ref several => Err(invalid(&format!(
            "{} occurrences start on line {line} in {path}, so `line` cannot choose between them. \
             Use a longer old_string that includes the text around the one to change.",
            several.len()
        ))),
    }
}

fn snippet(content: &str, byte: usize) -> String {
    let line = content[..byte].matches('\n').count();
    content
        .lines()
        .enumerate()
        .skip(line.saturating_sub(1))
        .take(3)
        .map(|(i, text)| format!("{:>6}  {}", i + 1, text.trim_end_matches('\r')))
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct EditFileTool {
    workspace_root: PathBuf,
    scope: Option<PathScope>,
    protected: ProtectedPaths,
}

impl EditFileTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::scoped(workspace_root, None)
    }

    pub fn scoped(workspace_root: PathBuf, scope: Option<PathScope>) -> Self {
        let protected = ProtectedPaths::for_repo(&workspace_root);
        Self::guarded(workspace_root, scope, protected)
    }

    pub fn guarded(
        workspace_root: PathBuf,
        scope: Option<PathScope>,
        protected: ProtectedPaths,
    ) -> Self {
        Self {
            workspace_root,
            scope,
            protected,
        }
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        let string = |d: &str| PropertySchema {
            schema_type: SchemaType::String,
            description: Some(d.to_string()),
            items: None,
        };
        let mut props = HashMap::new();
        props.insert(
            "path".to_string(),
            string("Path to an existing file (relative to workspace root)"),
        );
        props.insert(
            "old_string".to_string(),
            string("Exact text to replace, copied from read_file including indentation"),
        );
        props.insert("new_string".to_string(), string("Text to put in its place"));
        props.insert(
            "line".to_string(),
            PropertySchema {
                schema_type: SchemaType::Integer,
                description: Some(
                    "Line on which the occurrence to replace starts, when old_string matches more than once"
                        .to_string(),
                ),
                items: None,
            },
        );
        props.insert(
            "replace_all".to_string(),
            PropertySchema {
                schema_type: SchemaType::Boolean,
                description: Some(
                    "Replace every match instead of requiring exactly one (default false)"
                        .to_string(),
                ),
                items: None,
            },
        );
        ToolDefinition {
            function: FunctionDefinition {
                name: "edit_file".to_string(),
                description: "Replace an exact piece of text in an existing file. Call read_file first and copy old_string exactly, including indentation. If it matches more than once, pass line. Use write_file only to create a new file.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some(props),
                    required: Some(vec!["path".to_string(), "old_string".to_string(), "new_string".to_string()]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let required = |key: &str| {
            args.get(key)
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidArguments {
                    message: format!("Missing or invalid '{key}' parameter"),
                })
        };
        let path_str = required("path")?;
        let old_string = required("old_string")?;
        let new_string = required("new_string")?;
        let replace_all = match args.get("replace_all") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(ToolError::InvalidArguments {
                    message: "'replace_all' must be true or false".to_string(),
                })
            }
        };
        let line = match args.get("line") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64().filter(|number| *number >= 1) {
                Some(number) => Some(number as usize),
                None => return Err(invalid("'line' must be a whole number of 1 or more")),
            },
        };
        if line.is_some() && replace_all {
            return Err(invalid(
                "Pass either line, to change one occurrence, or replace_all, to change \
                 every one, not both.",
            ));
        }
        if old_string.is_empty() {
            return Err(invalid(
                "old_string is empty. Copy the exact text to replace from read_file. \
                 To create or fully rewrite a file use write_file.",
            ));
        }
        if old_string == new_string {
            return Err(invalid(
                "old_string and new_string are identical, so nothing would change. \
                 Put the corrected text in new_string.",
            ));
        }
        if !old_string.contains("\\n") && has_stray_escaped_newline(new_string) {
            return Err(literal_newline("new_string"));
        }

        let path = Path::new(path_str);
        let safe_path = resolve_write_target(
            self.scope.as_ref(),
            &self.protected,
            "edit_file",
            path,
            &self.workspace_root,
        )?;
        let (mut file, content) = open_text_for_edit("edit_file", path_str, &safe_path)?;

        let crlf = uses_crlf(&content);
        let (old, new) = if crlf {
            (to_crlf(old_string), to_crlf(new_string))
        } else {
            (old_string.to_string(), new_string.to_string())
        };
        let positions: Vec<usize> = content
            .match_indices(old.as_str())
            .map(|(i, _)| i)
            .collect();
        if positions.is_empty() {
            return Err(invalid(&no_match_message(path_str, &content, old_string)));
        }
        let first = match line {
            Some(line) => position_on_line(path_str, &content, &old, &positions, line)?,
            None if positions.len() > 1 && !replace_all => {
                return Err(invalid(&multiple_match_message(
                    path_str, &content, &positions,
                )))
            }
            None => positions[0],
        };

        let updated = if replace_all {
            content.replace(old.as_str(), &new)
        } else {
            let (head, tail) = (&content[..first], &content[first + old.len()..]);
            format!("{head}{new}{tail}")
        };
        if updated.len() as u64 > MAX_EDIT_FILE_BYTES {
            return Err(too_large("edit_file", path_str));
        }

        let before = snippet(&content, first);
        let after = snippet(&updated, first);

        replace_contents(&mut file, &updated)?;

        Ok(json!({
            "path": path_str,
            "replacements": if replace_all { positions.len() } else { 1 },
            "before": before,
            "after": after,
            "success": true
        }))
    }

    fn name(&self) -> &str {
        "edit_file"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }
}

const INSERT_CONTEXT_LINES: usize = 2;

fn line_offset(content: &str, line: usize) -> usize {
    match line.checked_sub(2) {
        None if content.starts_with('\u{feff}') => '\u{feff}'.len_utf8(),
        None => 0,
        Some(newline) => content
            .match_indices('\n')
            .nth(newline)
            .map_or(content.len(), |(i, _)| i + 1),
    }
}

fn surrounding_lines(content: &str, line: usize, inserted: usize) -> String {
    let first = line.saturating_sub(1 + INSERT_CONTEXT_LINES);
    let end = line - 1 + inserted + INSERT_CONTEXT_LINES;
    content
        .lines()
        .enumerate()
        .skip(first)
        .take(end - first)
        .map(|(i, text)| format!("{:>6}  {text}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct InsertLineTool {
    workspace_root: PathBuf,
    scope: Option<PathScope>,
    protected: ProtectedPaths,
}

impl InsertLineTool {
    pub fn guarded(
        workspace_root: PathBuf,
        scope: Option<PathScope>,
        protected: ProtectedPaths,
    ) -> Self {
        Self {
            workspace_root,
            scope,
            protected,
        }
    }
}

#[async_trait]
impl Tool for InsertLineTool {
    fn definition(&self) -> ToolDefinition {
        let property = |schema_type, d: &str| PropertySchema {
            schema_type,
            description: Some(d.to_string()),
            items: None,
        };
        let props = HashMap::from([
            (
                "path".to_string(),
                property(
                    SchemaType::String,
                    "Path to an existing file (relative to workspace root)",
                ),
            ),
            (
                "line".to_string(),
                property(
                    SchemaType::Integer,
                    "Line number to insert before; 1 is the first line",
                ),
            ),
            (
                "content".to_string(),
                property(
                    SchemaType::String,
                    "The whole new line or lines, with real line breaks",
                ),
            ),
        ]);
        ToolDefinition {
            function: FunctionDefinition {
                name: "insert_line".to_string(),
                description: "ADD new lines to an existing file without changing any line already there. content is inserted before line number `line`: 1 is the top of the file and total lines + 1 appends at the end (read_file shows the total in its header). To CHANGE existing lines use edit_file.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some(props),
                    required: Some(vec!["path".to_string(), "line".to_string(), "content".to_string()]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let Some(map) = args.as_object() else {
            return Err(invalid(
                "insert_line takes a JSON object with path, line and content. \
                 Nothing was written.",
            ));
        };
        if let Some(key) = map
            .keys()
            .find(|key| !["path", "line", "content"].contains(&key.as_str()))
        {
            return Err(invalid(&format!(
                "unknown argument '{key}': insert_line takes only path, line and content. \
                 Nothing was written."
            )));
        }
        let required = |key: &str| {
            map.get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::InvalidArguments {
                    message: format!("Missing or invalid '{key}' parameter"),
                })
        };
        let path_str = required("path")?;
        let text = required("content")?;
        let Some(requested) = map.get("line").and_then(Value::as_u64) else {
            return Err(invalid(
                "'line' is required and must be a JSON whole number of 1 or more. \
                 Nothing was written.",
            ));
        };
        if text.is_empty() {
            return Err(invalid(
                "'content' is empty. Send the line to insert; a single line break inserts \
                 a blank line. Nothing was written.",
            ));
        }
        if has_stray_escaped_newline(text) {
            return Err(literal_newline("content"));
        }

        let safe_path = resolve_write_target(
            self.scope.as_ref(),
            &self.protected,
            "insert_line",
            Path::new(path_str),
            &self.workspace_root,
        )?;
        let (mut file, content) = open_text_for_edit("insert_line", path_str, &safe_path)?;

        let total = content.lines().count();
        let Some(line) = usize::try_from(requested)
            .ok()
            .filter(|line| (1..=total + 1).contains(line))
        else {
            return Err(invalid(&format!(
                "line {requested} is out of range: {path_str} has {total} lines, so line must \
                 be from 1 to {last} ({last} appends at the end). Nothing was written.",
                last = total + 1
            )));
        };

        let crlf = uses_crlf(&content);
        let mut block = text.to_string();
        if !block.ends_with('\n') {
            block.push('\n');
        }
        if crlf {
            block = to_crlf(&block);
        }
        let offset = line_offset(&content, line);
        let (head, tail) = content.split_at(offset);
        let separator = match (line > 1 && !head.ends_with('\n'), crlf) {
            (false, _) => "",
            (true, false) => "\n",
            (true, true) => "\r\n",
        };
        let updated = format!("{head}{separator}{block}{tail}");
        if updated.len() as u64 > MAX_EDIT_FILE_BYTES {
            return Err(too_large("insert_line", path_str));
        }
        let inserted = block.matches('\n').count();
        let snippet = surrounding_lines(&updated, line, inserted);

        replace_contents(&mut file, &updated)?;

        Ok(json!({
            "path": path_str,
            "line": line,
            "lines_inserted": inserted,
            "total_lines": updated.lines().count(),
            "snippet": snippet,
            "success": true
        }))
    }

    fn name(&self) -> &str {
        "insert_line"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }
}

pub struct ListDirTool {
    workspace_root: PathBuf,
    scope: Option<PathScope>,
}

impl ListDirTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::scoped(workspace_root, None)
    }

    /// A lister that, when `scope` is present, reports only files inside the
    /// identity's `scope.read_paths` and the directories that lead to them.
    pub fn scoped(workspace_root: PathBuf, scope: Option<PathScope>) -> Self {
        Self {
            workspace_root,
            scope,
        }
    }

    fn readable(&self, path: &Path, root: &Path) -> bool {
        match &self.scope {
            Some(scope) => scope.permits(PathAccess::Read, relative_to(path, root)),
            None => true,
        }
    }

    fn leads_to_readable(&self, dir: &Path, root: &Path) -> bool {
        match &self.scope {
            Some(scope) => scope.contains_readable(dir, root),
            None => true,
        }
    }

    fn list_recursive(
        &self,
        dir: &Path,
        root: &Path,
        pattern: Option<&str>,
        entries: &mut Vec<Value>,
    ) -> ToolResult<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            let name = entry.file_name().to_string_lossy().to_string();
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();

            if file_type.is_dir() {
                self.list_recursive(&path, root, pattern, entries)?;
            } else {
                if !self.readable(&path, root) {
                    continue;
                }
                if let Some(pat) = pattern {
                    if !glob::Pattern::new(pat)
                        .map_err(|e| ToolError::InvalidArguments {
                            message: format!("Invalid glob pattern: {}", e),
                        })?
                        .matches(&name)
                    {
                        continue;
                    }
                }

                entries.push(json!({
                    "name": name,
                    "path": relative,
                    "is_dir": false,
                    "is_file": true,
                }));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Tool for ListDirTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "list_directory".to_string(),
                description: "List files and directories in a path.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "path".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Path to list (relative to workspace root, defaults to '.')"
                                        .to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "recursive".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Boolean,
                                description: Some(
                                    "Whether to list recursively (default: false)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "pattern".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Glob pattern to filter files (e.g., '*.rs')".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec![]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");

        let path = Path::new(path_str);
        let root = canonical_root(&self.workspace_root)?;
        let safe_path = validate_path_within_workspace(path, &self.workspace_root)?;

        let recursive = args
            .get("recursive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let pattern = args.get("pattern").and_then(|v| v.as_str());

        let mut entries = Vec::new();

        if recursive {
            self.list_recursive(&safe_path, &root, pattern, &mut entries)?;
        } else {
            for entry in std::fs::read_dir(&safe_path)? {
                let entry = entry?;
                let file_type = entry.file_type()?;
                let name = entry.file_name().to_string_lossy().to_string();
                let visible = if file_type.is_dir() {
                    self.leads_to_readable(&entry.path(), &root)
                } else {
                    self.readable(&entry.path(), &root)
                };
                if !visible {
                    continue;
                }

                if let Some(pat) = pattern {
                    if !glob::Pattern::new(pat)
                        .map_err(|e| ToolError::InvalidArguments {
                            message: format!("Invalid glob pattern: {}", e),
                        })?
                        .matches(&name)
                    {
                        continue;
                    }
                }

                entries.push(json!({
                    "name": name,
                    "is_dir": file_type.is_dir(),
                    "is_file": file_type.is_file(),
                }));
            }
        }

        Ok(json!({
            "path": path_str,
            "entries": entries,
            "count": entries.len()
        }))
    }

    fn name(&self) -> &str {
        "list_directory"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::None
    }
}

pub struct SearchTool {
    workspace_root: PathBuf,
    scope: Option<PathScope>,
}

impl SearchTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::scoped(workspace_root, None)
    }

    /// A searcher that, when `scope` is present, reads only files inside the
    /// identity's `scope.read_paths`.
    pub fn scoped(workspace_root: PathBuf, scope: Option<PathScope>) -> Self {
        Self {
            workspace_root,
            scope,
        }
    }

    fn readable(&self, path: &Path, root: &Path) -> bool {
        match &self.scope {
            Some(scope) => scope.permits(PathAccess::Read, relative_to(path, root)),
            None => true,
        }
    }

    fn search_recursive(
        &self,
        dir: &Path,
        root: &Path,
        regex: &regex::Regex,
        file_pattern: Option<&str>,
        max_results: usize,
        results: &mut Vec<Value>,
    ) -> ToolResult<()> {
        if results.len() >= max_results {
            return Ok(());
        }

        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;

            if file_type.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || name == "target" || name == "node_modules" {
                    continue;
                }
                self.search_recursive(&path, root, regex, file_pattern, max_results, results)?;
            } else if file_type.is_file() {
                if !self.readable(&path, root) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();

                if let Some(pat) = file_pattern {
                    if !glob::Pattern::new(pat)
                        .map_err(|e| ToolError::InvalidArguments {
                            message: format!("Invalid glob pattern: {}", e),
                        })?
                        .matches(&name)
                    {
                        continue;
                    }
                }

                if let Ok(content) = std::fs::read_to_string(&path) {
                    let relative = relative_to(&path, root).to_string_lossy().to_string();

                    for (line_num, line) in content.lines().enumerate() {
                        if results.len() >= max_results {
                            return Ok(());
                        }

                        if regex.is_match(line) {
                            results.push(json!({
                                "file": relative,
                                "line": line_num + 1,
                                "content": line,
                            }));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Tool for SearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "search".to_string(),
                description: "Search for a pattern in files. Returns matching lines with context."
                    .to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "pattern".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some("Regex pattern to search for".to_string()),
                                items: None,
                            },
                        );
                        props.insert(
                            "path".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Path to search in (defaults to workspace root)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "file_pattern".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Glob pattern to filter files (e.g., '*.rs')".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "max_results".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Integer,
                                description: Some(
                                    "Maximum number of results to return (default: 50)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec!["pattern".to_string()]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let pattern_str = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments {
                message: "Missing or invalid 'pattern' parameter".to_string(),
            })?;

        let regex = regex::Regex::new(pattern_str).map_err(|e| ToolError::InvalidArguments {
            message: format!("Invalid regex pattern: {}", e),
        })?;

        let path_str = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let path = Path::new(path_str);
        let root = canonical_root(&self.workspace_root)?;
        let dir = validate_path_within_workspace(path, &self.workspace_root)?;

        let file_pattern = args.get("file_pattern").and_then(|v| v.as_str());
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(50) as usize;

        let mut results = Vec::new();
        self.search_recursive(&dir, &root, &regex, file_pattern, max_results, &mut results)?;

        Ok(json!({
            "pattern": pattern_str,
            "results": results,
            "count": results.len()
        }))
    }

    fn name(&self) -> &str {
        "search"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::None
    }
}

pub struct GitStatusTool {
    workspace_root: PathBuf,
}

impl GitStatusTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root }
    }
}

#[async_trait]
impl Tool for GitStatusTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "git_status".to_string(),
                description: "Get the current git repository status including branch, staged files, and modified files.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some(HashMap::new()),
                    required: Some(vec![]),
                },
            },
        }
    }

    async fn execute(&self, _args: Value) -> ToolResult<Value> {
        use crate::entities::git::GitRepository;

        let repo = GitRepository::detect(&self.workspace_root).ok_or_else(|| {
            ToolError::ExecutionFailed {
                message: "Not a git repository".to_string(),
            }
        })?;

        Ok(json!({
            "branch": repo.current_branch,
            "commit": repo.head_commit,
            "is_dirty": repo.is_dirty,
            "staged_files": repo.staged_files,
            "modified_files": repo.modified_files,
            "untracked_files": repo.untracked_files,
            "summary": repo.summary()
        }))
    }

    fn name(&self) -> &str {
        "git_status"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::None
    }
}

pub struct GitDiffTool {
    workspace_root: PathBuf,
}

impl GitDiffTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root }
    }
}

#[async_trait]
impl Tool for GitDiffTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "git_diff".to_string(),
                description: "Show git diff for files. Can show staged or unstaged changes."
                    .to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "path".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Path to diff (optional, defaults to all files)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "staged".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::Boolean,
                                description: Some(
                                    "Show staged changes instead of unstaged (default: false)"
                                        .to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec![]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let path = args.get("path").and_then(|v| v.as_str());
        let staged = args
            .get("staged")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(&self.workspace_root);

        if staged {
            cmd.args(["diff", "--cached"]);
        } else {
            cmd.arg("diff");
        }

        if let Some(p) = path {
            cmd.arg("--").arg(p);
        }

        let output = cmd.output().map_err(|e| ToolError::ExecutionFailed {
            message: format!("Failed to run git diff: {}", e),
        })?;

        if !output.status.success() {
            return Err(ToolError::ExecutionFailed {
                message: String::from_utf8_lossy(&output.stderr).to_string(),
            });
        }

        let diff = String::from_utf8_lossy(&output.stdout).to_string();

        Ok(json!({
            "diff": diff,
            "staged": staged,
            "path": path.unwrap_or("(all files)"),
            "has_changes": !diff.is_empty()
        }))
    }

    fn name(&self) -> &str {
        "git_diff"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::None
    }
}

pub struct RunCommandTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl RunCommandTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for RunCommandTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "run_command".to_string(),
                description: "Run a shell command in the dev container workspace.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "command".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "The shell command to run (passed to sh -c)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec!["command".to_string()]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArguments {
                message: "Missing or invalid 'command' parameter".to_string(),
            })?;

        let result = crate::container::exec_in_container(
            &self.container_handle,
            &["sh", "-c", command],
            self.working_dir.as_deref(),
        )
        .map_err(|e| ToolError::ExecutionFailed {
            message: e.to_string(),
        })?;

        Ok(json!({
            "stdout": result.stdout,
            "stderr": result.stderr,
            "success": result.success,
        }))
    }

    fn name(&self) -> &str {
        "run_command"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }
}

pub fn cargo_deny_args(check: Option<&str>) -> Vec<String> {
    let mut args = vec!["cargo".to_string(), "deny".to_string(), "check".to_string()];
    if let Some(category) = check {
        args.push(category.to_string());
    }
    args
}

pub fn cargo_audit_args() -> Vec<String> {
    vec!["cargo".to_string(), "audit".to_string()]
}

/// Argument vector for `trunk build`, optionally in release mode.
pub fn trunk_build_args(release: bool) -> Vec<String> {
    let mut args = vec!["trunk".to_string(), "build".to_string()];
    if release {
        args.push("--release".to_string());
    }
    args
}

/// `sqlx migrate` subcommands the agent may run.
pub const SQLX_MIGRATE_COMMANDS: [&str; 3] = ["run", "info", "revert"];

/// Argument vector for `sqlx migrate <command>`.
pub fn sqlx_migrate_args(command: &str) -> Vec<String> {
    vec![
        "sqlx".to_string(),
        "migrate".to_string(),
        command.to_string(),
    ]
}

/// Working directory inside the container for a workspace-relative
/// directory: `base` itself for the workspace root, `base/<rel>` otherwise.
pub fn member_working_dir(base: &str, rel: &std::path::Path) -> String {
    if rel.as_os_str().is_empty() {
        base.to_string()
    } else {
        format!("{base}/{}", rel.display())
    }
}

pub fn cargo_build_args(package: Option<&str>, release: bool) -> Vec<String> {
    let mut args = vec!["cargo".to_string(), "build".to_string()];
    if let Some(pkg) = package {
        args.push("--package".to_string());
        args.push(pkg.to_string());
    }
    if release {
        args.push("--release".to_string());
    }
    args
}

pub fn cargo_test_args(package: Option<&str>, test_filter: Option<&str>) -> Vec<String> {
    let mut args = vec!["cargo".to_string(), "test".to_string()];
    if let Some(pkg) = package {
        args.push("--package".to_string());
        args.push(pkg.to_string());
    }
    if let Some(filter) = test_filter {
        args.push(filter.to_string());
    }
    args
}

pub fn cargo_check_args(package: Option<&str>) -> Vec<String> {
    let mut args = vec!["cargo".to_string(), "check".to_string()];
    if let Some(pkg) = package {
        args.push("--package".to_string());
        args.push(pkg.to_string());
    }
    args
}

pub fn cargo_bench_args(package: Option<&str>, bench_filter: Option<&str>) -> Vec<String> {
    let mut args = vec!["cargo".to_string(), "bench".to_string()];
    if let Some(pkg) = package {
        args.push("--package".to_string());
        args.push(pkg.to_string());
    }
    if let Some(filter) = bench_filter {
        args.push(filter.to_string());
    }
    args
}

pub fn cargo_run_args(
    package: Option<&str>,
    bin: Option<&str>,
    extra_args: &[String],
) -> Vec<String> {
    let mut args = vec!["cargo".to_string(), "run".to_string()];
    if let Some(pkg) = package {
        args.push("--package".to_string());
        args.push(pkg.to_string());
    }
    if let Some(b) = bin {
        args.push("--bin".to_string());
        args.push(b.to_string());
    }
    if !extra_args.is_empty() {
        args.push("--".to_string());
        args.extend_from_slice(extra_args);
    }
    args
}

fn reject_option_like(field: &str, value: Option<&str>) -> ToolResult<()> {
    match value {
        Some(v) if v.starts_with('-') => Err(ToolError::InvalidArguments {
            message: format!("'{field}' must not start with '-': {v}"),
        }),
        _ => Ok(()),
    }
}

fn run_cargo_argv(
    handle: &crate::container::ContainerHandle,
    working_dir: Option<&str>,
    argv: &[String],
) -> ToolResult<Value> {
    let command = argv.join(" ");
    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let result =
        crate::container::exec_in_container(handle, &argv_refs, working_dir).map_err(|e| {
            ToolError::ExecutionFailed {
                message: e.to_string(),
            }
        })?;
    Ok(json!({
        "stdout": result.stdout,
        "stderr": result.stderr,
        "success": result.success,
        "command": command,
    }))
}

fn cargo_build_definition() -> ToolDefinition {
    ToolDefinition {
        function: FunctionDefinition {
            name: "cargo_build".to_string(),
            description: "Build the cargo project inside the dev container.".to_string(),
            parameters: JsonSchema {
                schema_type: SchemaType::Object,
                properties: Some({
                    let mut props = HashMap::new();
                    props.insert(
                        "package".to_string(),
                        PropertySchema {
                            schema_type: SchemaType::String,
                            description: Some(
                                "Package to build (omit for entire workspace)".to_string(),
                            ),
                            items: None,
                        },
                    );
                    props.insert(
                        "release".to_string(),
                        PropertySchema {
                            schema_type: SchemaType::String,
                            description: Some("Set to 'true' to build in release mode".to_string()),
                            items: None,
                        },
                    );
                    props
                }),
                required: None,
            },
        },
    }
}

fn cargo_test_definition() -> ToolDefinition {
    ToolDefinition {
        function: FunctionDefinition {
            name: "cargo_test".to_string(),
            description: "Run cargo tests inside the dev container.".to_string(),
            parameters: JsonSchema {
                schema_type: SchemaType::Object,
                properties: Some({
                    let mut props = HashMap::new();
                    props.insert(
                        "package".to_string(),
                        PropertySchema {
                            schema_type: SchemaType::String,
                            description: Some(
                                "Package to test (omit for entire workspace)".to_string(),
                            ),
                            items: None,
                        },
                    );
                    props.insert(
                        "test_filter".to_string(),
                        PropertySchema {
                            schema_type: SchemaType::String,
                            description: Some("Test name filter (substring match)".to_string()),
                            items: None,
                        },
                    );
                    props
                }),
                required: None,
            },
        },
    }
}

fn cargo_check_definition() -> ToolDefinition {
    ToolDefinition {
        function: FunctionDefinition {
            name: "cargo_check".to_string(),
            description: "Run cargo check (type and borrow checking without compilation) inside the dev container.".to_string(),
            parameters: JsonSchema {
                schema_type: SchemaType::Object,
                properties: Some({
                    let mut props = HashMap::new();
                    props.insert(
                        "package".to_string(),
                        PropertySchema {
                            schema_type: SchemaType::String,
                            description: Some("Package to check (omit for entire workspace)".to_string()),
                            items: None,
                        },
                    );
                    props
                }),
                required: None,
            },
        },
    }
}

pub struct CargoBuildTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl CargoBuildTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for CargoBuildTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        cargo_build_definition()
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let package = args.get("package").and_then(|v| v.as_str());
        let release = args.get("release").and_then(|v| v.as_str()) == Some("true");
        reject_option_like("package", package)?;
        let argv = cargo_build_args(package, release);
        run_cargo_argv(&self.container_handle, self.working_dir.as_deref(), &argv)
    }

    fn name(&self) -> &str {
        "cargo_build"
    }
}

pub struct CargoTestTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl CargoTestTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for CargoTestTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        cargo_test_definition()
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let package = args.get("package").and_then(|v| v.as_str());
        let test_filter = args.get("test_filter").and_then(|v| v.as_str());
        reject_option_like("package", package)?;
        reject_option_like("test_filter", test_filter)?;
        let argv = cargo_test_args(package, test_filter);
        run_cargo_argv(&self.container_handle, self.working_dir.as_deref(), &argv)
    }

    fn name(&self) -> &str {
        "cargo_test"
    }
}

pub struct CargoCheckTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl CargoCheckTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for CargoCheckTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        cargo_check_definition()
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let package = args.get("package").and_then(|v| v.as_str());
        reject_option_like("package", package)?;
        let argv = cargo_check_args(package);
        run_cargo_argv(&self.container_handle, self.working_dir.as_deref(), &argv)
    }

    fn name(&self) -> &str {
        "cargo_check"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CargoVerb {
    Check,
    Test,
    Build,
}

impl CargoVerb {
    pub fn from_tool(name: &str) -> Option<Self> {
        match name {
            "cargo_check" => Some(Self::Check),
            "cargo_test" => Some(Self::Test),
            "cargo_build" => Some(Self::Build),
            _ => None,
        }
    }

    fn tool_name(self) -> &'static str {
        match self {
            Self::Check => "cargo_check",
            Self::Test => "cargo_test",
            Self::Build => "cargo_build",
        }
    }

    pub fn argv(self, args: &Value) -> ToolResult<Vec<String>> {
        let package = args.get("package").and_then(|v| v.as_str());
        reject_option_like("package", package)?;
        let mut argv = match self {
            Self::Check => cargo_check_args(package),
            Self::Test => {
                let filter = args.get("test_filter").and_then(|v| v.as_str());
                reject_option_like("test_filter", filter)?;
                cargo_test_args(package, filter)
            }
            Self::Build => {
                let release = args.get("release").and_then(|v| v.as_str()) == Some("true");
                cargo_build_args(package, release)
            }
        };
        argv.insert(2, "--offline".to_string());
        Ok(argv)
    }
}

pub struct SandboxedCargoTool {
    verb: CargoVerb,
    sandbox: std::sync::Arc<crate::exec_sandbox::SandboxedCargo>,
}

impl SandboxedCargoTool {
    pub fn new(
        verb: CargoVerb,
        sandbox: std::sync::Arc<crate::exec_sandbox::SandboxedCargo>,
    ) -> Self {
        Self { verb, sandbox }
    }
}

#[async_trait]
impl Tool for SandboxedCargoTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        match self.verb {
            CargoVerb::Check => cargo_check_definition(),
            CargoVerb::Test => cargo_test_definition(),
            CargoVerb::Build => cargo_build_definition(),
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let argv = self.verb.argv(&args)?;
        let sandbox = std::sync::Arc::clone(&self.sandbox);
        tokio::task::spawn_blocking(move || sandbox.run_json(&argv))
            .await
            .map_err(|e| ToolError::ExecutionFailed {
                message: e.to_string(),
            })?
            .map_err(|e| ToolError::ExecutionFailed {
                message: e.to_string(),
            })
    }

    fn name(&self) -> &str {
        self.verb.tool_name()
    }
}

pub struct CargoBenchTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl CargoBenchTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for CargoBenchTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "cargo_bench".to_string(),
                description: "Run cargo benchmarks inside the dev container.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "package".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Package to benchmark (omit for entire workspace)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "bench_filter".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Benchmark name filter (substring match)".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: None,
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let package = args.get("package").and_then(|v| v.as_str());
        let bench_filter = args.get("bench_filter").and_then(|v| v.as_str());
        reject_option_like("package", package)?;
        reject_option_like("bench_filter", bench_filter)?;
        let argv = cargo_bench_args(package, bench_filter);
        run_cargo_argv(&self.container_handle, self.working_dir.as_deref(), &argv)
    }

    fn name(&self) -> &str {
        "cargo_bench"
    }
}

pub struct CargoRunTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl CargoRunTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for CargoRunTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "cargo_run".to_string(),
                description: "Run a cargo binary inside the dev container.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "package".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some("Package containing the binary".to_string()),
                                items: None,
                            },
                        );
                        props.insert(
                            "bin".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Binary name to run (omit if package has only one binary)"
                                        .to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "args".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Space-separated arguments to pass to the binary".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: None,
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let package = args.get("package").and_then(|v| v.as_str());
        let bin = args.get("bin").and_then(|v| v.as_str());
        let extra_args: Vec<String> = args
            .get("args")
            .and_then(|v| v.as_str())
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        reject_option_like("package", package)?;
        reject_option_like("bin", bin)?;
        let argv = cargo_run_args(package, bin, &extra_args);
        run_cargo_argv(&self.container_handle, self.working_dir.as_deref(), &argv)
    }

    fn name(&self) -> &str {
        "cargo_run"
    }
}

pub struct CargoDenyTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl CargoDenyTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for CargoDenyTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Repository
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "cargo_deny".to_string(),
                description: "Check dependencies for license violations and security advisories. \
                              Reads deny.toml for policy. \
                              Example: call with {} to run all checks, \
                              or {\"check\": \"advisories\"} to run one category. \
                              Returns { stdout, stderr, success, command }."
                    .to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "check".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Category to check: advisories, bans, licenses, or sources. \
                                     Omit to check all."
                                        .to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: None,
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let check = args.get("check").and_then(|v| v.as_str());
        reject_option_like("check", check)?;
        let argv = cargo_deny_args(check);
        run_cargo_argv(&self.container_handle, self.working_dir.as_deref(), &argv)
    }

    fn name(&self) -> &str {
        "cargo_deny"
    }
}

pub struct CargoAuditTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl CargoAuditTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for CargoAuditTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Repository
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "cargo_audit".to_string(),
                description: "Audit Cargo.lock for known security vulnerabilities. \
                              Example: call with {} to audit all dependencies. \
                              Returns { stdout, stderr, success, command }."
                    .to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some(HashMap::new()),
                    required: None,
                },
            },
        }
    }

    async fn execute(&self, _args: Value) -> ToolResult<Value> {
        let argv = cargo_audit_args();
        run_cargo_argv(&self.container_handle, self.working_dir.as_deref(), &argv)
    }

    fn name(&self) -> &str {
        "cargo_audit"
    }
}

pub struct TrunkBuildTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl TrunkBuildTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for TrunkBuildTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "trunk_build".to_string(),
                description: crate::capabilities::find_capability("trunk_build")
                    .map(|c| c.description)
                    .unwrap_or_default()
                    .to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "release".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Set to 'true' to build in release mode".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: None,
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let release = args.get("release").and_then(|v| v.as_str()) == Some("true");
        let argv = trunk_build_args(release);
        let command = argv.join(" ");
        let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let result = crate::container::exec_in_container(
            &self.container_handle,
            &argv_refs,
            self.working_dir.as_deref(),
        )
        .map_err(|e| ToolError::ExecutionFailed {
            message: e.to_string(),
        })?;
        Ok(json!({
            "stdout": result.stdout,
            "stderr": result.stderr,
            "success": result.success,
            "command": command,
            "working_dir": self.working_dir,
        }))
    }

    fn name(&self) -> &str {
        "trunk_build"
    }
}

pub struct SqlxMigrateTool {
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    working_dir: Option<String>,
}

impl SqlxMigrateTool {
    pub fn new(
        container_handle: std::sync::Arc<crate::container::ContainerHandle>,
        working_dir: Option<String>,
    ) -> Self {
        Self {
            container_handle,
            working_dir,
        }
    }
}

#[async_trait]
impl Tool for SqlxMigrateTool {
    fn effect_class(&self) -> EffectClass {
        EffectClass::Workspace
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "sqlx_migrate".to_string(),
                description: crate::capabilities::find_capability("sqlx_migrate")
                    .map(|c| c.description)
                    .unwrap_or_default()
                    .to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "command".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Migration command: run (default), info, or revert".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: None,
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let command_name = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("run");
        if !SQLX_MIGRATE_COMMANDS.contains(&command_name) {
            return Err(ToolError::InvalidArguments {
                message: format!(
                    "unknown sqlx migrate command '{command_name}'; expected one of {}",
                    SQLX_MIGRATE_COMMANDS.join(", ")
                ),
            });
        }
        let argv = sqlx_migrate_args(command_name);
        let command = argv.join(" ");
        let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let result = crate::container::exec_in_container(
            &self.container_handle,
            &argv_refs,
            self.working_dir.as_deref(),
        )
        .map_err(|e| ToolError::ExecutionFailed {
            message: e.to_string(),
        })?;
        Ok(json!({
            "stdout": result.stdout,
            "stderr": result.stderr,
            "success": result.success,
            "command": command,
            "working_dir": self.working_dir,
        }))
    }

    fn name(&self) -> &str {
        "sqlx_migrate"
    }
}

/// GitHub API connection status for transparent degradation.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum GitHubStatus {
    /// Successfully connected to GitHub API.
    Connected,
    /// No GITHUB_TOKEN environment variable configured.
    #[default]
    NoToken,
    /// API call failed with an error message.
    ApiError(String),
}

/// GitHub PR status data collected from git and GitHub REST API.
#[derive(Debug, Clone, Default)]
pub struct PrStatusData {
    /// PR number (e.g., "#42")
    pub pr_number: Option<u64>,
    /// Linked issue number (e.g., "#17")
    pub issue_number: Option<u64>,
    /// PR status: "draft", "ready", "merged", "closed"
    pub pr_status: Option<String>,
    /// Review state: "approved", "changes-requested", "review-required"
    pub review_state: Option<String>,
    /// Number of files with merge conflicts
    pub conflict_count: Option<usize>,
    /// List of conflicting file paths
    pub conflict_files: Vec<String>,
    /// Commits ahead of upstream
    pub ahead: Option<usize>,
    /// Commits behind upstream
    pub behind: Option<usize>,
    /// Lines added
    pub additions: Option<usize>,
    /// Lines deleted
    pub deletions: Option<usize>,
    /// CI status: "pass", "fail", "pending"
    pub ci_status: Option<String>,
    /// Failing CI check names
    pub ci_failing_checks: Vec<String>,
    /// Whether automerge is enabled
    pub automerge: bool,
    /// Days since last update (staleness)
    pub staleness_days: Option<u64>,
    /// Current branch name
    pub branch: Option<String>,
    /// Short HEAD commit SHA (fallback when no PR)
    pub head_sha: Option<String>,
    /// Whether this branch has an upstream
    pub has_upstream: bool,
    /// Changed file paths (for diff detail)
    pub changed_files: Vec<String>,
    /// GitHub API connection status
    pub github_status: GitHubStatus,
}

impl PrStatusData {
    /// Format as L0 compact single-line status.
    ///
    /// Only includes salient (non-default) fields. Omitted fields represent
    /// non-salient states (e.g., no conflicts, automerge disabled).
    pub fn to_l0(&self) -> String {
        let mut parts = Vec::new();

        // PR number or commit SHA as context anchor
        if let Some(pr) = self.pr_number {
            parts.push(format!("#{}", pr));
        } else if let Some(ref sha) = self.head_sha {
            parts.push(sha.clone());
        }

        // Linked issue
        if let Some(issue) = self.issue_number {
            parts.push(format!("#{}", issue));
        }

        // PR status (only show draft, since "ready" is implied if reviews exist)
        if let Some(ref status) = self.pr_status {
            match status.as_str() {
                "draft" => parts.push("draft".to_string()),
                "merged" => parts.push("merged".to_string()),
                "closed" => parts.push("closed".to_string()),
                "ready" => parts.push("ready".to_string()),
                _ => {}
            }
        }

        // Review state (only show when salient)
        if let Some(ref review) = self.review_state {
            match review.as_str() {
                "approved" => parts.push("approved".to_string()),
                "changes-requested" => parts.push("changes-requested".to_string()),
                _ => {}
            }
        }

        // Merge conflicts
        if let Some(count) = self.conflict_count {
            if count > 0 {
                parts.push(format!("conflicts:{}", count));
            }
        }

        // Sync state (ahead/behind)
        if !self.has_upstream {
            parts.push("no-upstream".to_string());
        } else {
            if let Some(behind) = self.behind {
                if behind > 0 {
                    parts.push(format!("behind:{}", behind));
                }
            }
            if let Some(ahead) = self.ahead {
                if ahead > 0 {
                    parts.push(format!("ahead:{}", ahead));
                }
            }
        }

        // Diff stats
        if let (Some(a), Some(d)) = (self.additions, self.deletions) {
            parts.push(format!("+{}/-{}", a, d));
        }

        // CI status
        if let Some(ref ci) = self.ci_status {
            match ci.as_str() {
                "pass" => parts.push("ci:pass".to_string()),
                "fail" => parts.push("ci:fail".to_string()),
                "pending" => parts.push("ci:pending".to_string()),
                _ => {}
            }
        }

        // Automerge (only show when enabled, since disabled is default)
        if self.automerge {
            parts.push("automerge".to_string());
        }

        // Staleness
        if let Some(days) = self.staleness_days {
            if days > 0 {
                parts.push(format!("{}d", days));
            }
        }

        // GitHub connection status (visible degradation)
        match &self.github_status {
            GitHubStatus::Connected => {}
            GitHubStatus::NoToken => parts.push("[github:unconfigured]".to_string()),
            GitHubStatus::ApiError(_) => parts.push("[github:error]".to_string()),
        }

        parts.join(" ")
    }

    /// Format L1 detail for a specific field.
    pub fn to_l1(&self, field: &str) -> Result<String, String> {
        match field {
            "conflicts" => {
                if self.conflict_files.is_empty() {
                    Ok("No merge conflicts.".to_string())
                } else {
                    Ok(format!(
                        "Conflicting files ({}):\n{}",
                        self.conflict_files.len(),
                        self.conflict_files
                            .iter()
                            .map(|f| format!("  - {}", f))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ))
                }
            }
            "ci" => {
                let status = self.ci_status.as_deref().unwrap_or("unknown");
                if self.ci_failing_checks.is_empty() {
                    Ok(format!("CI status: {}", status))
                } else {
                    Ok(format!(
                        "CI status: {}\nFailing checks:\n{}",
                        status,
                        self.ci_failing_checks
                            .iter()
                            .map(|c| format!("  - {}", c))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ))
                }
            }
            "diff" => {
                let stats = match (self.additions, self.deletions) {
                    (Some(a), Some(d)) => format!("+{}/-{}", a, d),
                    _ => "no diff data".to_string(),
                };
                if self.changed_files.is_empty() {
                    Ok(format!("Diff: {}", stats))
                } else {
                    Ok(format!(
                        "Diff: {}\nChanged files ({}):\n{}",
                        stats,
                        self.changed_files.len(),
                        self.changed_files
                            .iter()
                            .map(|f| format!("  - {}", f))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ))
                }
            }
            "sync" => {
                if !self.has_upstream {
                    Ok("No upstream tracking branch configured.".to_string())
                } else {
                    let ahead = self.ahead.unwrap_or(0);
                    let behind = self.behind.unwrap_or(0);
                    Ok(format!(
                        "Sync: {} ahead, {} behind upstream",
                        ahead, behind
                    ))
                }
            }
            "review" => {
                let state = self.review_state.as_deref().unwrap_or("none");
                Ok(format!("Review state: {}", state))
            }
            "automerge" => Ok(format!(
                "Automerge: {}",
                if self.automerge {
                    "enabled"
                } else {
                    "disabled"
                }
            )),
            "staleness" => match self.staleness_days {
                Some(days) => Ok(format!("Last updated {} days ago", days)),
                None => Ok("Staleness data not available.".to_string()),
            },
            "github" => match &self.github_status {
                GitHubStatus::Connected => {
                    Ok("GitHub API: connected (token configured)".to_string())
                }
                GitHubStatus::NoToken => Ok(
                    "GitHub API: not configured. Set GITHUB_TOKEN env var with repo:status and read:org scopes to enable PR data, CI status, and review information.".to_string(),
                ),
                GitHubStatus::ApiError(msg) => {
                    Ok(format!("GitHub API: error — {}", msg))
                }
            },
            _ => Err(format!(
                "Unknown field '{}'. Valid fields: conflicts, ci, diff, sync, review, automerge, staleness, github",
                field
            )),
        }
    }
}

/// Collect PR status data from git and (optionally) the GitHub REST API.
fn collect_pr_status(workspace_root: &Path) -> ToolResult<PrStatusData> {
    let mut data = PrStatusData::default();

    // -- Git-based data --

    // Branch and HEAD SHA
    let branch_output = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(workspace_root)
        .output()
        .map_err(|e| ToolError::ExecutionFailed {
            message: format!("Failed to get branch: {}", e),
        })?;
    if branch_output.status.success() {
        let branch = String::from_utf8_lossy(&branch_output.stdout)
            .trim()
            .to_string();
        if !branch.is_empty() {
            data.branch = Some(branch);
        }
    }

    let sha_output = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(workspace_root)
        .output()
        .map_err(|e| ToolError::ExecutionFailed {
            message: format!("Failed to get HEAD SHA: {}", e),
        })?;
    if sha_output.status.success() {
        data.head_sha = Some(
            String::from_utf8_lossy(&sha_output.stdout)
                .trim()
                .to_string(),
        );
    }

    // Ahead/behind upstream
    let tracking_output = std::process::Command::new("git")
        .args(["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
        .current_dir(workspace_root)
        .output();

    match tracking_output {
        Ok(ref output) if output.status.success() => {
            data.has_upstream = true;
            let counts = String::from_utf8_lossy(&output.stdout);
            let parts: Vec<&str> = counts.trim().split('\t').collect();
            if parts.len() == 2 {
                data.ahead = parts[0].parse().ok();
                data.behind = parts[1].parse().ok();
            }
        }
        _ => {
            data.has_upstream = false;
        }
    }

    // Diff stats against upstream (or default branch)
    let diff_base = if data.has_upstream {
        "@{upstream}".to_string()
    } else {
        // Try origin/main, then origin/master
        let main_check = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "origin/main"])
            .current_dir(workspace_root)
            .output();
        if main_check.map(|o| o.status.success()).unwrap_or(false) {
            "origin/main".to_string()
        } else {
            "origin/master".to_string()
        }
    };

    let diff_stat_output = std::process::Command::new("git")
        .args(["diff", "--stat", &diff_base])
        .current_dir(workspace_root)
        .output();

    if let Ok(ref output) = diff_stat_output {
        if output.status.success() {
            let stat_text = String::from_utf8_lossy(&output.stdout);
            // Parse "X files changed, Y insertions(+), Z deletions(-)" from last line
            if let Some(last_line) = stat_text.lines().last() {
                let mut additions = 0usize;
                let mut deletions = 0usize;
                for part in last_line.split(',') {
                    let part = part.trim();
                    if part.contains("insertion") {
                        if let Some(n) = part.split_whitespace().next() {
                            additions = n.parse().unwrap_or(0);
                        }
                    } else if part.contains("deletion") {
                        if let Some(n) = part.split_whitespace().next() {
                            deletions = n.parse().unwrap_or(0);
                        }
                    }
                }
                data.additions = Some(additions);
                data.deletions = Some(deletions);
            }
        }
    }

    // Changed files list (for L1 diff detail)
    let diff_files_output = std::process::Command::new("git")
        .args(["diff", "--name-only", &diff_base])
        .current_dir(workspace_root)
        .output();

    if let Ok(ref output) = diff_files_output {
        if output.status.success() {
            data.changed_files = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| l.to_string())
                .collect();
        }
    }

    // Merge conflicts (check for unmerged paths)
    let conflict_output = std::process::Command::new("git")
        .args(["diff", "--name-only", "--diff-filter=U"])
        .current_dir(workspace_root)
        .output();

    if let Ok(ref output) = conflict_output {
        if output.status.success() {
            let files: Vec<String> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| l.to_string())
                .collect();
            if !files.is_empty() {
                data.conflict_count = Some(files.len());
                data.conflict_files = files;
            }
        }
    }

    // -- GitHub REST API data (explicit degradation) --
    let token = std::env::var("GITHUB_TOKEN").ok();

    if let Some(ref token) = token {
        match fetch_github_pr_data(workspace_root, &data, token) {
            Ok(gh_data) => {
                data.pr_number = gh_data.pr_number.or(data.pr_number);
                data.issue_number = gh_data.issue_number.or(data.issue_number);
                data.pr_status = gh_data.pr_status.or(data.pr_status);
                data.review_state = gh_data.review_state.or(data.review_state);
                data.ci_status = gh_data.ci_status.or(data.ci_status);
                data.ci_failing_checks = if gh_data.ci_failing_checks.is_empty() {
                    data.ci_failing_checks
                } else {
                    gh_data.ci_failing_checks
                };
                data.automerge = gh_data.automerge;
                data.staleness_days = gh_data.staleness_days.or(data.staleness_days);
                if let Some(count) = gh_data.conflict_count {
                    if data.conflict_count.is_none() {
                        data.conflict_count = Some(count);
                    }
                }
                data.github_status = GitHubStatus::Connected;
            }
            Err(e) => {
                data.github_status = GitHubStatus::ApiError(e);
            }
        }
    }
    // else: data.github_status remains NoToken (the default)

    Ok(data)
}

/// Parse a GitHub remote URL into (owner, repo).
pub(crate) fn parse_github_remote(url: &str) -> Option<(String, String)> {
    // Handle SSH: git@github.com:owner/repo.git
    if let Some(rest) = url.strip_prefix("git@github.com:") {
        let path = rest.trim_end_matches(".git");
        let (owner, repo) = path.split_once('/')?;
        if !owner.is_empty() && !repo.is_empty() {
            return Some((owner.to_string(), repo.to_string()));
        }
    }
    // Handle HTTPS: https://github.com/owner/repo.git
    if url.contains("github.com") {
        let path = url
            .split("github.com")
            .nth(1)?
            .trim_start_matches('/')
            .trim_start_matches(':')
            .trim_end_matches(".git");
        let (owner, repo) = path.split_once('/')?;
        if !owner.is_empty() && !repo.is_empty() {
            return Some((owner.to_string(), repo.to_string()));
        }
    }
    None
}

/// Fetch PR data from the GitHub REST API. Returns partial data on success,
/// or an error message string on failure.
fn fetch_github_pr_data(
    workspace_root: &Path,
    local_data: &PrStatusData,
    token: &str,
) -> Result<PrStatusData, String> {
    let mut gh_data = PrStatusData::default();

    // Get remote URL
    let remote_output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(workspace_root)
        .output()
        .map_err(|e| format!("failed to get git remote: {}", e))?;

    if !remote_output.status.success() {
        return Err("no 'origin' remote configured".to_string());
    }

    let remote_url = String::from_utf8_lossy(&remote_output.stdout)
        .trim()
        .to_string();
    let (owner, repo) =
        parse_github_remote(&remote_url).ok_or_else(|| "not a GitHub remote".to_string())?;

    let branch = local_data
        .branch
        .as_deref()
        .ok_or_else(|| "no branch detected".to_string())?;

    let client = reqwest::blocking::Client::new();
    let api_base = "https://api.github.com";

    // Find PR for current branch
    let pr_url = format!(
        "{}/repos/{}/{}/pulls?head={}:{}&state=open",
        api_base, owner, repo, owner, branch
    );
    let pr_resp = client
        .get(&pr_url)
        .header("Authorization", format!("Bearer {}", token))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "nanna-coder-harness")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|e| format!("GitHub API request failed: {}", e))?;

    if !pr_resp.status().is_success() {
        let status = pr_resp.status();
        return Err(format!("GitHub API returned {}", status));
    }

    let prs: Vec<Value> = pr_resp
        .json()
        .map_err(|e| format!("failed to parse PR response: {}", e))?;

    let pr_json = match prs.first() {
        Some(pr) => pr,
        None => return Ok(gh_data), // No open PR for this branch — not an error
    };

    // PR number
    gh_data.pr_number = pr_json.get("number").and_then(|v| v.as_u64());

    // PR status (draft/ready/merged/closed)
    let is_draft = pr_json
        .get("draft")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let state = pr_json.get("state").and_then(|v| v.as_str()).unwrap_or("");
    gh_data.pr_status = Some(match (state, is_draft) {
        (_, true) => "draft".to_string(),
        ("closed", _) => "closed".to_string(),
        _ => "ready".to_string(),
    });

    // Merge conflicts from mergeable_state
    if let Some(mergeable_state) = pr_json.get("mergeable_state").and_then(|v| v.as_str()) {
        if mergeable_state == "dirty" {
            gh_data.conflict_count = Some(1);
        }
    }

    // Automerge
    gh_data.automerge = pr_json
        .get("auto_merge")
        .map(|v| !v.is_null())
        .unwrap_or(false);

    // Staleness
    if let Some(updated_at) = pr_json.get("updated_at").and_then(|v| v.as_str()) {
        if let Ok(updated) = chrono::DateTime::parse_from_rfc3339(updated_at) {
            let now = chrono::Utc::now();
            let duration = now.signed_duration_since(updated);
            gh_data.staleness_days = Some(duration.num_days() as u64);
        }
    }

    // Linked issues from body (look for "Closes #N" / "Fixes #N" patterns)
    if let Some(body) = pr_json.get("body").and_then(|v| v.as_str()) {
        let issue_re =
            regex::Regex::new(r"(?i)(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\s+#(\d+)").ok();
        if let Some(re) = issue_re {
            if let Some(caps) = re.captures(body) {
                if let Some(num) = caps.get(1).and_then(|m| m.as_str().parse::<u64>().ok()) {
                    gh_data.issue_number = Some(num);
                }
            }
        }
    }

    let pr_number = match gh_data.pr_number {
        Some(n) => n,
        None => return Ok(gh_data),
    };

    // Fetch reviews for review decision
    let reviews_url = format!(
        "{}/repos/{}/{}/pulls/{}/reviews",
        api_base, owner, repo, pr_number
    );
    if let Ok(reviews_resp) = client
        .get(&reviews_url)
        .header("Authorization", format!("Bearer {}", token))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "nanna-coder-harness")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
    {
        if reviews_resp.status().is_success() {
            if let Ok(reviews) = reviews_resp.json::<Vec<Value>>() {
                // Use the last substantive review state per reviewer
                let mut latest_states: HashMap<String, String> = HashMap::new();
                for review in &reviews {
                    let user = review
                        .get("user")
                        .and_then(|u| u.get("login"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let state = review.get("state").and_then(|v| v.as_str()).unwrap_or("");
                    if state == "APPROVED" || state == "CHANGES_REQUESTED" || state == "DISMISSED" {
                        latest_states.insert(user.to_string(), state.to_string());
                    }
                }
                if latest_states.values().any(|s| s == "CHANGES_REQUESTED") {
                    gh_data.review_state = Some("changes-requested".to_string());
                } else if latest_states.values().any(|s| s == "APPROVED") {
                    gh_data.review_state = Some("approved".to_string());
                } else if !latest_states.is_empty() {
                    gh_data.review_state = Some("review-required".to_string());
                }
            }
        }
    }

    // Fetch CI status via check-runs
    let head_sha = pr_json
        .get("head")
        .and_then(|h| h.get("sha"))
        .and_then(|v| v.as_str());
    if let Some(sha) = head_sha {
        let checks_url = format!(
            "{}/repos/{}/{}/commits/{}/check-runs",
            api_base, owner, repo, sha
        );
        if let Ok(checks_resp) = client
            .get(&checks_url)
            .header("Authorization", format!("Bearer {}", token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "nanna-coder-harness")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
        {
            if checks_resp.status().is_success() {
                if let Ok(checks_json) = checks_resp.json::<Value>() {
                    if let Some(check_runs) =
                        checks_json.get("check_runs").and_then(|v| v.as_array())
                    {
                        let mut has_fail = false;
                        let mut has_pending = false;
                        let mut failing_names = Vec::new();

                        for check in check_runs {
                            let conclusion = check
                                .get("conclusion")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let status = check.get("status").and_then(|v| v.as_str()).unwrap_or("");
                            let name = check
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown");

                            if conclusion == "failure" || conclusion == "timed_out" {
                                has_fail = true;
                                failing_names.push(name.to_string());
                            } else if status == "queued"
                                || status == "in_progress"
                                || status == "waiting"
                            {
                                has_pending = true;
                            }
                        }

                        gh_data.ci_status = Some(if has_fail {
                            "fail".to_string()
                        } else if has_pending {
                            "pending".to_string()
                        } else {
                            "pass".to_string()
                        });
                        gh_data.ci_failing_checks = failing_names;
                    }
                }
            }
        }
    }

    Ok(gh_data)
}

pub struct GitHubPrStatusTool {
    workspace_root: PathBuf,
}

impl GitHubPrStatusTool {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self { workspace_root }
    }
}

#[async_trait]
impl Tool for GitHubPrStatusTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            function: FunctionDefinition {
                name: "github_pr_status".to_string(),
                description: "Get GitHub PR status. L0: compact single-line status. L1: detailed expansion of a specific field.".to_string(),
                parameters: JsonSchema {
                    schema_type: SchemaType::Object,
                    properties: Some({
                        let mut props = HashMap::new();
                        props.insert(
                            "level".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Detail level: 'l0' for compact status line (default), 'l1' for expanded field detail".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props.insert(
                            "field".to_string(),
                            PropertySchema {
                                schema_type: SchemaType::String,
                                description: Some(
                                    "Field to expand (required for l1). Options: conflicts, ci, diff, sync, review, automerge, staleness, github".to_string(),
                                ),
                                items: None,
                            },
                        );
                        props
                    }),
                    required: Some(vec![]),
                },
            },
        }
    }

    async fn execute(&self, args: Value) -> ToolResult<Value> {
        let level = args.get("level").and_then(|v| v.as_str()).unwrap_or("l0");

        let data = collect_pr_status(&self.workspace_root)?;
        let github_connected = data.github_status == GitHubStatus::Connected;

        match level {
            "l0" => {
                let status_line = data.to_l0();
                Ok(json!({
                    "level": "l0",
                    "status": status_line,
                    "github_connected": github_connected
                }))
            }
            "l1" => {
                let field = args.get("field").and_then(|v| v.as_str()).ok_or_else(|| {
                    ToolError::InvalidArguments {
                        message: "Missing 'field' parameter for l1 query".to_string(),
                    }
                })?;

                let detail = data
                    .to_l1(field)
                    .map_err(|e| ToolError::InvalidArguments { message: e })?;

                Ok(json!({
                    "level": "l1",
                    "field": field,
                    "detail": detail,
                    "github_connected": github_connected
                }))
            }
            _ => Err(ToolError::InvalidArguments {
                message: format!("Invalid level '{}'. Use 'l0' or 'l1'.", level),
            }),
        }
    }

    fn name(&self) -> &str {
        "github_pr_status"
    }

    fn effect_class(&self) -> EffectClass {
        EffectClass::Repository
    }
}

pub fn create_tool_registry(workspace_root: &std::path::Path) -> ToolRegistry {
    let protected = ProtectedPaths::for_repo(workspace_root);
    create_tool_registry_guarded(workspace_root, protected)
}

/// [`create_tool_registry`] for a checkout the caller works in directly:
/// the repository's `.nanna/protected.toml` is read first and a bad
/// declaration is an error.
pub fn create_tool_registry_in_checkout(
    workspace_root: &std::path::Path,
) -> Result<ToolRegistry, ProtectedConfigError> {
    let extras = ProtectedExtras::load(workspace_root)?;
    let policy = RepoPolicy::load(workspace_root)?;
    let protected =
        ProtectedPaths::for_repo_with_extras(workspace_root, &extras).with_policy(policy);
    Ok(create_tool_registry_guarded(workspace_root, protected))
}

/// [`create_tool_registry`] enforcing an explicit protected set.
pub fn create_tool_registry_guarded(
    workspace_root: &std::path::Path,
    protected: ProtectedPaths,
) -> ToolRegistry {
    create_tool_registry_with_scope(workspace_root, None, None, protected)
}

/// The default tools restricted to `identity`: file tools carry the
/// identity's [`PathScope`] and the registry is [`ToolRegistry::scoped_for`]
/// the identity.
pub fn create_tool_registry_for(
    workspace_root: &std::path::Path,
    identity: &AgentIdentity,
) -> Result<ToolRegistry, ScopeError> {
    let protected = ProtectedPaths::for_repo(workspace_root);
    create_tool_registry_for_guarded(workspace_root, identity, protected)
}

/// [`create_tool_registry_for`] enforcing an explicit protected set.
pub fn create_tool_registry_for_guarded(
    workspace_root: &std::path::Path,
    identity: &AgentIdentity,
    protected: ProtectedPaths,
) -> Result<ToolRegistry, ScopeError> {
    let scope = PathScope::from_identity(identity)?;
    Ok(
        create_tool_registry_with_scope(workspace_root, Some(scope), Some(identity), protected)
            .scoped_for(identity),
    )
}

fn create_tool_registry_with_scope(
    workspace_root: &std::path::Path,
    scope: Option<PathScope>,
    pr_identity: Option<&AgentIdentity>,
    protected: ProtectedPaths,
) -> ToolRegistry {
    let root = workspace_root.to_path_buf();
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(EchoTool::new()));
    registry.register(Box::new(CalculatorTool::new()));
    registry.register(Box::new(ReadFileTool::scoped(root.clone(), scope.clone())));
    registry.register(Box::new(WriteFileTool::guarded(
        root.clone(),
        scope.clone(),
        protected.clone(),
    )));
    registry.register(Box::new(EditFileTool::guarded(
        root.clone(),
        scope.clone(),
        protected.clone(),
    )));
    registry.register(Box::new(InsertLineTool::guarded(
        root.clone(),
        scope.clone(),
        protected.clone(),
    )));
    registry.register(Box::new(ListDirTool::scoped(root.clone(), scope.clone())));
    registry.register(Box::new(SearchTool::scoped(root, scope)));
    registry.register(Box::new(GitStatusTool::new(workspace_root.to_path_buf())));
    registry.register(Box::new(GitDiffTool::new(workspace_root.to_path_buf())));
    registry.register(Box::new(GitHubPrStatusTool::new(
        workspace_root.to_path_buf(),
    )));
    if let Some(identity) = pr_identity {
        crate::pr_tools::register_guarded(&mut registry, workspace_root, identity, &protected);
        if crate::exec_capabilities::wants_exec_tools(identity) {
            let env = crate::exec_capabilities::Environment::detect();
            registry.register_exec_capabilities(workspace_root, identity, &env);
        }
    }
    registry
}

/// The working directory inside the dev container where the worktree is mounted.
pub const CONTAINER_WORKSPACE_DIR: &str = "/workspace";

pub fn create_container_tool_registry(
    workspace_root: &std::path::Path,
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    container_working_dir: &str,
) -> ToolRegistry {
    let protected = ProtectedPaths::for_repo(workspace_root);
    create_container_tool_registry_guarded(
        workspace_root,
        container_handle,
        container_working_dir,
        protected,
    )
}

/// [`create_container_tool_registry`] enforcing an explicit protected set.
pub fn create_container_tool_registry_guarded(
    workspace_root: &std::path::Path,
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    container_working_dir: &str,
    protected: ProtectedPaths,
) -> ToolRegistry {
    let mut registry = create_tool_registry_guarded(workspace_root, protected);
    // Deliberately overrides any `run_command` entry from `create_tool_registry`
    // with a container-bound version; if `create_tool_registry` ever adds a
    // `run_command` tool, this override is intentional and expected.
    registry.register(Box::new(RunCommandTool::new(
        container_handle.clone(),
        Some(container_working_dir.to_string()),
    )));
    if workspace_root.join("Cargo.toml").exists() {
        let wd = Some(container_working_dir.to_string());
        registry.register(Box::new(CargoBuildTool::new(
            container_handle.clone(),
            wd.clone(),
        )));
        registry.register(Box::new(CargoTestTool::new(
            container_handle.clone(),
            wd.clone(),
        )));
        registry.register(Box::new(CargoCheckTool::new(
            container_handle.clone(),
            wd.clone(),
        )));
        registry.register(Box::new(CargoBenchTool::new(
            container_handle.clone(),
            wd.clone(),
        )));
        registry.register(Box::new(CargoRunTool::new(
            container_handle.clone(),
            wd.clone(),
        )));
        let detected = crate::capabilities::detect_capability_locations(workspace_root);
        for (cap, rel) in detected {
            let member_wd = Some(member_working_dir(container_working_dir, &rel));
            match cap.id {
                "cargo_deny" => registry.register(Box::new(CargoDenyTool::new(
                    container_handle.clone(),
                    wd.clone(),
                ))),
                "cargo_audit" => registry.register(Box::new(CargoAuditTool::new(
                    container_handle.clone(),
                    wd.clone(),
                ))),
                "trunk_build" => registry.register(Box::new(TrunkBuildTool::new(
                    container_handle.clone(),
                    member_wd,
                ))),
                "sqlx_migrate" => registry.register(Box::new(SqlxMigrateTool::new(
                    container_handle.clone(),
                    member_wd,
                ))),
                _ => {}
            }
        }
    }
    registry
}

/// The container-bound tools restricted to `identity`. `run_command`
/// survives the scoping only when `scope.tools` names it and the ceiling is
/// at least [`EffectClass::Workspace`], the class it declares.
pub fn create_container_tool_registry_for(
    workspace_root: &std::path::Path,
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    container_working_dir: &str,
    identity: &AgentIdentity,
) -> Result<ToolRegistry, ScopeError> {
    let protected = ProtectedPaths::for_repo(workspace_root);
    create_container_tool_registry_for_guarded(
        workspace_root,
        container_handle,
        container_working_dir,
        identity,
        protected,
    )
}

/// [`create_container_tool_registry_for`] enforcing an explicit protected
/// set.
pub fn create_container_tool_registry_for_guarded(
    workspace_root: &std::path::Path,
    container_handle: std::sync::Arc<crate::container::ContainerHandle>,
    container_working_dir: &str,
    identity: &AgentIdentity,
    protected: ProtectedPaths,
) -> Result<ToolRegistry, ScopeError> {
    let scope = PathScope::from_identity(identity)?;
    let mut registry =
        create_tool_registry_with_scope(workspace_root, Some(scope), Some(identity), protected);
    let working_dir = Some(container_working_dir.to_string());
    registry.register(Box::new(RunCommandTool::new(container_handle, working_dir)));
    Ok(registry.scoped_for(identity))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::DenialReason;
    use proptest::prelude::*;

    struct StubTool {
        name: String,
        class: EffectClass,
    }

    impl StubTool {
        fn boxed(name: &str, class: EffectClass) -> Box<dyn Tool> {
            Box::new(Self {
                name: name.to_string(),
                class,
            })
        }
    }

    #[async_trait]
    impl Tool for StubTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                function: FunctionDefinition {
                    name: self.name.clone(),
                    description: String::new(),
                    parameters: JsonSchema {
                        schema_type: SchemaType::Object,
                        properties: None,
                        required: None,
                    },
                },
            }
        }

        async fn execute(&self, _args: Value) -> ToolResult<Value> {
            Ok(json!({ "class": self.class.as_str() }))
        }

        fn name(&self) -> &str {
            &self.name
        }

        fn effect_class(&self) -> EffectClass {
            self.class
        }
    }

    fn held_log(repo: &str) -> Arc<EscalationLog> {
        use crate::escalation::{Escalation, EscalationSource, Severity};
        let log = Arc::new(EscalationLog::in_memory());
        let incident = Escalation::new(
            Severity::Incident,
            EscalationSource::Rollout,
            repo,
            "p99 breached",
        )
        .with_id("inc-1");
        log.hold(&incident, chrono::Utc::now()).unwrap();
        log
    }

    struct AllowAuditor;

    #[async_trait]
    impl crate::action_auditor::ActionAuditor for AllowAuditor {
        fn name(&self) -> &str {
            "allow-everything"
        }

        async fn review_action(
            &self,
            _review: &ActionReview,
            _context: &ActionContext<'_>,
        ) -> Result<ActionVerdict, crate::action_auditor::ActionAuditError> {
            Ok(ActionVerdict::Allow)
        }
    }

    fn allow_gate() -> Arc<ActionGate> {
        Arc::new(ActionGate::new(
            Arc::new(AllowAuditor),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ))
    }

    fn gated(log: Arc<EscalationLog>, repo: Option<&str>) -> ToolRegistry {
        let mut registry = ToolRegistry::new()
            .with_production_hold(log, repo.map(str::to_string))
            .with_action_gate(allow_gate(), subject(EffectClass::Production));
        registry.register(StubTool::boxed("deploy", EffectClass::Production));
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        registry
    }

    #[tokio::test]
    async fn production_hold_refuses_production_tools_and_names_the_incident() {
        let registry = gated(held_log("example/repo"), Some("example/repo"));
        let err = registry.execute("deploy", json!({})).await.unwrap_err();
        assert!(
            matches!(&err, ToolError::ProductionHeld { repo, escalation_id, .. } if repo == "example/repo" && escalation_id == "inc-1")
        );
        assert!(err.to_string().contains("inc-1"));
        assert!(err.to_string().contains("p99 breached"));
        assert!(registry.execute("push", json!({})).await.is_ok());
    }

    #[tokio::test]
    async fn production_hold_scopes_to_the_repo_unless_unscoped() {
        let other = gated(held_log("example/repo"), Some("example/other"));
        assert!(other.execute("deploy", json!({})).await.is_ok());
        let any = gated(held_log("example/repo"), None);
        assert!(any.execute("deploy", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn production_tools_run_once_the_hold_is_resolved_or_absent() {
        let log = held_log("example/repo");
        let registry = gated(log.clone(), Some("example/repo"));
        assert!(registry.execute("deploy", json!({})).await.is_err());
        let grant = crate::escalation::ResolveGrant::check(true, None).unwrap();
        log.resolve(&grant, "inc-1", chrono::Utc::now()).unwrap();
        assert!(registry.execute("deploy", json!({})).await.is_ok());
        let mut ungated =
            ToolRegistry::new().with_action_gate(allow_gate(), subject(EffectClass::Production));
        ungated.register(StubTool::boxed("deploy", EffectClass::Production));
        assert!(ungated.execute("deploy", json!({})).await.is_ok());
    }

    fn names(tools: &[&dyn Tool]) -> Vec<String> {
        tools.iter().map(|tool| tool.name().to_string()).collect()
    }

    const EXPECTED_CLASSES: [(&str, EffectClass); 11] = [
        ("calculate", EffectClass::None),
        ("echo", EffectClass::None),
        ("edit_file", EffectClass::Workspace),
        ("git_diff", EffectClass::None),
        ("git_status", EffectClass::None),
        ("github_pr_status", EffectClass::Repository),
        ("insert_line", EffectClass::Workspace),
        ("list_directory", EffectClass::None),
        ("read_file", EffectClass::None),
        ("search", EffectClass::None),
        ("write_file", EffectClass::Workspace),
    ];

    #[test]
    fn every_default_tool_declares_the_expected_effect_class() {
        let registry = create_tool_registry(Path::new("."));
        let mut registered = registry.list_tools();
        registered.sort_unstable();
        let expected: Vec<&str> = EXPECTED_CLASSES.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            registered, expected,
            "every registered tool must be classified"
        );
        for (name, class) in EXPECTED_CLASSES {
            assert_eq!(registry.effect_class_of(name), Some(class), "{name}");
        }
    }

    #[test]
    fn trunk_and_sqlx_tools_declare_workspace_effects() {
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "effects-test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        assert_eq!(
            TrunkBuildTool::new(handle.clone(), None).effect_class(),
            EffectClass::Workspace
        );
        assert_eq!(
            SqlxMigrateTool::new(handle, None).effect_class(),
            EffectClass::Workspace
        );
    }

    #[test]
    fn run_command_declares_the_maximum_class_it_can_reach() {
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "effects-test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        let registry =
            create_container_tool_registry(Path::new("."), handle, CONTAINER_WORKSPACE_DIR);
        assert_eq!(
            registry.effect_class_of("run_command"),
            Some(EffectClass::Workspace)
        );
        let workspace_names = names(&registry.at_most(EffectClass::Workspace));
        assert!(workspace_names.contains(&"run_command".to_string()));
        assert!(!workspace_names.contains(&"github_pr_status".to_string()));
    }

    #[test]
    fn at_most_workspace_excludes_repository_tools() {
        let registry = create_tool_registry(Path::new("."));
        let allowed = names(&registry.at_most(EffectClass::Workspace));
        assert_eq!(
            allowed,
            vec![
                "calculate",
                "echo",
                "edit_file",
                "git_diff",
                "git_status",
                "insert_line",
                "list_directory",
                "read_file",
                "search",
                "write_file",
            ]
        );
        let everything = names(&registry.at_most(EffectClass::Production));
        assert_eq!(everything.len(), EXPECTED_CLASSES.len());
    }

    #[test]
    fn with_class_and_by_class_partition_the_registry() {
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("deploy", EffectClass::Production));
        registry.register(StubTool::boxed("ls", EffectClass::None));
        registry.register(StubTool::boxed("cat", EffectClass::None));
        registry.register(StubTool::boxed("push", EffectClass::Repository));

        assert_eq!(
            names(&registry.with_class(EffectClass::None)),
            vec!["cat", "ls"]
        );
        assert_eq!(
            names(&registry.with_class(EffectClass::Ci)),
            Vec::<String>::new()
        );

        let grouped = registry.by_class();
        assert_eq!(grouped.len(), EffectClass::ALL.len());
        assert_eq!(grouped[&EffectClass::None], vec!["cat", "ls"]);
        assert_eq!(grouped[&EffectClass::Workspace], Vec::<&str>::new());
        assert_eq!(grouped[&EffectClass::Repository], vec!["push"]);
        assert_eq!(grouped[&EffectClass::Production], vec!["deploy"]);
    }

    #[tokio::test]
    async fn retain_at_most_drops_tools_above_the_ceiling() {
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("deploy", EffectClass::Production));
        registry.register(StubTool::boxed("edit", EffectClass::Workspace));
        registry.register(StubTool::boxed("ls", EffectClass::None));

        registry.retain_at_most(EffectClass::Workspace);

        let mut remaining = registry.list_tools();
        remaining.sort_unstable();
        assert_eq!(remaining, vec!["edit", "ls"]);
        assert!(matches!(
            registry.execute("deploy", json!({})).await,
            Err(ToolError::NotFound { .. })
        ));
        assert_eq!(
            registry.execute("edit", json!({})).await.unwrap()["class"],
            "workspace"
        );
    }

    fn any_class() -> impl Strategy<Value = EffectClass> {
        prop::sample::select(EffectClass::ALL.to_vec())
    }

    proptest! {
        #[test]
        fn at_most_keeps_exactly_the_tools_within_the_ceiling(
            classes in prop::collection::vec(any_class(), 0..12),
            ceiling in any_class(),
        ) {
            let mut registry = ToolRegistry::new();
            for (i, class) in classes.iter().enumerate() {
                registry.register(StubTool::boxed(&format!("tool_{i:02}"), *class));
            }

            let kept = registry.at_most(ceiling);
            prop_assert!(kept.iter().all(|tool| tool.effect_class() <= ceiling));
            let expected = classes.iter().filter(|class| **class <= ceiling).count();
            prop_assert_eq!(kept.len(), expected);
            let kept_names = names(&kept);
            let mut sorted = kept_names.clone();
            sorted.sort();
            prop_assert_eq!(kept_names, sorted);

            let grouped_total: usize = registry.by_class().values().map(Vec::len).sum();
            prop_assert_eq!(grouped_total, classes.len());

            registry.retain_at_most(ceiling);
            prop_assert_eq!(registry.list_tools().len(), expected);
        }
    }

    fn scoped_workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("api/sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("api/lib.rs"), "pub fn shared() {}").unwrap();
        std::fs::write(dir.path().join("api/sub/deep.rs"), "fn shared() {}").unwrap();
        std::fs::write(dir.path().join("docs/README.md"), "shared docs").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();
        dir
    }

    fn path_scope(writable: &[&str], readable: Option<&[&str]>) -> Option<PathScope> {
        let owned = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let readable = readable.map(owned);
        Some(PathScope::new("tester", &owned(writable), readable.as_deref()).unwrap())
    }

    fn denial(err: ToolError) -> ScopeDenial {
        match err {
            ToolError::ScopeDenied(denial) => denial,
            other => panic!("expected ScopeDenied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_file_outside_scope_paths_is_denied() {
        let ws = scoped_workspace();
        let tool = WriteFileTool::scoped(ws.path().to_path_buf(), path_scope(&["api/**"], None));

        let ok = tool
            .execute(json!({ "path": "api/new.rs", "content": "x" }))
            .await
            .unwrap();
        assert_eq!(ok["success"], true);
        assert!(ws.path().join("api/new.rs").exists());

        let err = tool
            .execute(json!({ "path": "docs/new.md", "content": "x" }))
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .starts_with("Scope denial: identity `tester` may not call `write_file`"));
        let denial = denial(err);
        assert_eq!(denial.identity, "tester");
        assert_eq!(denial.tool, "write_file");
        let expected = DenialReason::PathOutsideScope {
            access: PathAccess::Write,
            path: "docs/new.md".to_string(),
        };
        assert_eq!(denial.reason, expected);
        assert!(!ws.path().join("docs/new.md").exists());

        let escape = tool
            .execute(json!({ "path": "../escape.rs", "content": "x" }))
            .await
            .unwrap_err();
        assert!(matches!(escape, ToolError::PathSecurityViolation { .. }));
    }

    #[tokio::test]
    async fn reads_inside_the_worktree_but_outside_scope_paths_succeed() {
        let ws = scoped_workspace();
        let root = ws.path().to_path_buf();
        let read = ReadFileTool::scoped(root.clone(), path_scope(&["api/**"], None));
        let result = read
            .execute(json!({ "path": "docs/README.md" }))
            .await
            .unwrap();
        assert_eq!(result["total_lines"], 1);

        let list = ListDirTool::scoped(root.clone(), path_scope(&["api/**"], None));
        let listing = list.execute(json!({ "recursive": true })).await.unwrap();
        assert_eq!(listing["count"], 4);

        let search = SearchTool::scoped(root, path_scope(&["api/**"], None));
        let found = search
            .execute(json!({ "pattern": "shared" }))
            .await
            .unwrap();
        assert_eq!(found["count"], 3);
    }

    #[tokio::test]
    async fn read_file_honours_read_paths() {
        let ws = scoped_workspace();
        let scope = path_scope(&["api/**"], Some(&["api/**"]));
        let tool = ReadFileTool::scoped(ws.path().to_path_buf(), scope);
        assert!(tool.execute(json!({ "path": "api/lib.rs" })).await.is_ok());
        let err = tool
            .execute(json!({ "path": "docs/README.md" }))
            .await
            .unwrap_err();
        let expected = DenialReason::PathOutsideScope {
            access: PathAccess::Read,
            path: "docs/README.md".to_string(),
        };
        assert_eq!(denial(err).reason, expected);
    }

    #[tokio::test]
    async fn list_directory_shows_only_readable_files_and_the_directories_leading_to_them() {
        let ws = scoped_workspace();
        let scope = path_scope(&[], Some(&["api/sub/**"]));
        let tool = ListDirTool::scoped(ws.path().to_path_buf(), scope);

        let top = tool.execute(json!({})).await.unwrap();
        let names: Vec<&str> = top["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["api"]);

        let api = tool.execute(json!({ "path": "api" })).await.unwrap();
        let names: Vec<&str> = api["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["sub"]);

        let recursive = tool.execute(json!({ "recursive": true })).await.unwrap();
        let paths: Vec<String> = recursive["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap().replace('\\', "/"))
            .collect();
        assert_eq!(paths, vec!["api/sub/deep.rs"]);

        let filtered = tool
            .execute(json!({ "recursive": true, "pattern": "*.md" }))
            .await
            .unwrap();
        assert_eq!(filtered["count"], 0);
    }

    #[tokio::test]
    async fn search_skips_files_outside_read_paths() {
        let ws = scoped_workspace();
        let scope = path_scope(&[], Some(&["docs/**"]));
        let tool = SearchTool::scoped(ws.path().to_path_buf(), scope);
        let found = tool.execute(json!({ "pattern": "shared" })).await.unwrap();
        assert_eq!(found["count"], 1);
        let file = found["results"][0]["file"].as_str().unwrap();
        assert_eq!(file.replace('\\', "/"), "docs/README.md");
        let inside_api = tool
            .execute(json!({ "pattern": "shared", "path": "api" }))
            .await
            .unwrap();
        assert_eq!(inside_api["count"], 0);
    }

    fn identity_with(ceiling: EffectClass, tools: &[&str]) -> crate::identity::AgentIdentity {
        let mut identity = crate::identity::example();
        identity.scope.max_effect = ceiling;
        identity.scope.tools = tools.iter().map(|t| t.parse().unwrap()).collect();
        identity
    }

    fn sorted_names(registry: &ToolRegistry) -> Vec<String> {
        let mut names: Vec<String> = registry
            .list_tools()
            .iter()
            .map(|s| s.to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn workspace_ceiling_registry_holds_no_repository_ci_sandbox_or_production_tools() {
        let mut registry = create_tool_registry(Path::new("."));
        registry.register(StubTool::boxed("ci_trigger", EffectClass::Ci));
        registry.register(StubTool::boxed("sandbox_deploy", EffectClass::Sandbox));
        registry.register(StubTool::boxed("prod_rollout", EffectClass::Production));
        let identity = identity_with(EffectClass::Workspace, &["*"]);
        let scoped = registry.scoped_for(&identity);
        assert_eq!(scoped.identity(), Some("rust-implementer"));
        assert_eq!(
            sorted_names(&scoped),
            vec![
                "calculate",
                "echo",
                "edit_file",
                "git_diff",
                "git_status",
                "list_directory",
                "read_file",
                "search",
                "write_file"
            ]
        );
        for tool in scoped.at_most(EffectClass::Production) {
            assert!(
                tool.effect_class() <= EffectClass::Workspace,
                "{}",
                tool.name()
            );
        }
        let names: Vec<String> = scoped
            .get_definitions()
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(!names
            .iter()
            .any(|n| n == "github_pr_status" || n == "ci_trigger" || n == "prod_rollout"));
    }

    #[test]
    fn every_ceiling_enumerates_exactly_the_tools_at_or_below_it() {
        for ceiling in EffectClass::ALL {
            let mut registry = ToolRegistry::new();
            for class in EffectClass::ALL {
                registry.register(StubTool::boxed(&format!("tool_{class}"), class));
            }
            let scoped = registry.scoped_for(&identity_with(ceiling, &["tool_*"]));
            let expected: Vec<String> = EffectClass::ALL
                .iter()
                .filter(|c| **c <= ceiling)
                .map(|c| format!("tool_{c}"))
                .collect();
            let mut expected = expected;
            expected.sort();
            assert_eq!(sorted_names(&scoped), expected, "{ceiling}");
        }
    }

    #[test]
    fn tool_patterns_hide_tools_the_identity_did_not_name() {
        let registry = create_tool_registry(Path::new("."));
        let identity = identity_with(EffectClass::Production, &["read_file", "git_*"]);
        let scoped = registry.scoped_for(&identity);
        assert_eq!(
            sorted_names(&scoped),
            vec!["git_diff", "git_status", "read_file"]
        );
        assert!(scoped.get_tool("write_file").is_none());
    }

    #[tokio::test]
    async fn calls_to_tools_outside_scope_are_denied_and_counted() {
        let registry = create_tool_registry(Path::new("."));
        let identity = identity_with(EffectClass::Workspace, &["read_file"]);
        let scoped = registry.scoped_for(&identity);
        assert_eq!(scoped.denial_count(), 0);

        let err = scoped
            .execute("github_pr_status", json!({}))
            .await
            .unwrap_err();
        let first = denial(err);
        assert_eq!(first.identity, "rust-implementer");
        assert_eq!(first.tool, "github_pr_status");
        assert_eq!(first.reason, DenialReason::ToolNotInScope);

        let err = scoped.execute("no_such_tool", json!({})).await.unwrap_err();
        assert_eq!(denial(err).reason, DenialReason::ToolNotInScope);
        assert_eq!(scoped.denial_count(), 2);
        assert_eq!(scoped.denials().len(), 2);
        assert_eq!(scoped.denials()[1].tool, "no_such_tool");
    }

    #[tokio::test]
    async fn unscoped_registry_still_reports_not_found() {
        let registry = create_tool_registry(Path::new("."));
        assert_eq!(registry.identity(), None);
        let err = registry
            .execute("no_such_tool", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound { .. }));
        assert_eq!(registry.denial_count(), 0);
    }

    #[tokio::test]
    async fn read_only_unscoped_registry_denies_effectful_tools_and_records_them() {
        let registry = create_tool_registry(Path::new(".")).read_only_unscoped();
        assert_eq!(registry.identity(), Some(crate::scope::UNSCOPED_IDENTITY));
        assert!(registry
            .at_most(EffectClass::Production)
            .iter()
            .all(|tool| tool.effect_class() == EffectClass::None));
        let err = registry
            .execute("write_file", json!({"path": "x", "content": "y"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ScopeDenied(_)), "{err:?}");
        let denials = registry.denials();
        assert_eq!(denials.len(), 1);
        assert_eq!(denials[0].identity, crate::scope::UNSCOPED_IDENTITY);
        assert_eq!(denials[0].tool, "write_file");
        assert!(matches!(denials[0].reason, DenialReason::ToolNotInScope));
    }

    #[tokio::test]
    async fn a_gate_on_a_read_only_unscoped_registry_adds_no_reach_and_keeps_the_label() {
        let (auditor, gate) = counting_gate();
        let registry = create_tool_registry(Path::new("."))
            .read_only_unscoped()
            .with_action_gate(gate, subject(EffectClass::None));
        let err = registry
            .execute("github_pr_status", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ScopeDenied(_)), "{err:?}");
        assert_eq!(auditor.calls(), 0);
        assert!(registry.action_reviews().is_empty());
        assert_eq!(
            registry.denials()[0].identity,
            crate::scope::UNSCOPED_IDENTITY
        );
        assert!(registry
            .execute("echo", json!({"message": "hi"}))
            .await
            .is_ok());
        assert_eq!(auditor.calls(), 0);
    }

    #[tokio::test]
    async fn path_denials_raised_by_tools_are_recorded_on_the_registry() {
        let ws = scoped_workspace();
        let identity = identity_with(EffectClass::Workspace, &["write_file", "read_file"]);
        let registry = create_tool_registry_for(ws.path(), &identity).unwrap();
        assert_eq!(
            sorted_names(&registry),
            vec!["edit_file", "read_file", "write_file"]
        );

        let ok = registry
            .execute(
                "write_file",
                json!({ "path": "api/new.rs", "content": "x" }),
            )
            .await;
        assert!(ok.is_ok());
        let err = registry
            .execute(
                "write_file",
                json!({ "path": "Cargo.toml", "content": "x" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ScopeDenied(_)));
        let escape = registry
            .execute("write_file", json!({ "path": "../x", "content": "x" }))
            .await
            .unwrap_err();
        assert!(matches!(escape, ToolError::PathSecurityViolation { .. }));

        let denials = registry.denials();
        assert_eq!(denials.len(), 1);
        assert_eq!(denials[0].tool, "write_file");
        let expected = DenialReason::PathOutsideScope {
            access: PathAccess::Write,
            path: "Cargo.toml".to_string(),
        };
        assert_eq!(denials[0].reason, expected);
        assert_eq!(registry.denial_count(), 1);
    }

    #[test]
    fn scoped_registry_builders_reject_invalid_globs() {
        let mut identity = identity_with(EffectClass::Workspace, &["*"]);
        identity.scope.paths = vec!["[".to_string()];
        assert!(create_tool_registry_for(Path::new("."), &identity).is_err());
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "scope-test".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        let err = create_container_tool_registry_for(
            Path::new("."),
            handle,
            CONTAINER_WORKSPACE_DIR,
            &identity,
        );
        assert!(err.is_err());
    }

    #[test]
    fn container_registry_for_a_workspace_identity_keeps_run_command() {
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "scope-test".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        let mut identity = identity_with(EffectClass::Workspace, &["run_command", "read_file"]);
        identity.scope.paths = vec!["**".to_string()];
        let registry = create_container_tool_registry_for(
            Path::new("."),
            std::sync::Arc::clone(&handle),
            CONTAINER_WORKSPACE_DIR,
            &identity,
        )
        .unwrap();
        assert_eq!(sorted_names(&registry), vec!["read_file", "run_command"]);

        let path_scoped = identity_with(EffectClass::Workspace, &["run_command", "read_file"]);
        assert!(path_scoped.restricts_paths());
        let registry = create_container_tool_registry_for(
            Path::new("."),
            std::sync::Arc::clone(&handle),
            CONTAINER_WORKSPACE_DIR,
            &path_scoped,
        )
        .unwrap();
        assert_eq!(sorted_names(&registry), vec!["read_file"]);

        let read_only = identity_with(EffectClass::None, &["run_command", "read_file"]);
        let registry = create_container_tool_registry_for(
            Path::new("."),
            handle,
            CONTAINER_WORKSPACE_DIR,
            &read_only,
        )
        .unwrap();
        assert_eq!(sorted_names(&registry), vec!["read_file"]);
    }

    proptest! {
        #[test]
        fn a_scoped_registry_is_a_subset_of_the_unscoped_one_and_never_exceeds_the_ceiling(
            classes in prop::collection::vec(any_class(), 0..12),
            ceiling in any_class(),
            allowed in prop::collection::btree_set(0usize..12, 0..12),
        ) {
            let build = || {
                let mut registry = ToolRegistry::new();
                for (i, class) in classes.iter().enumerate() {
                    registry.register(StubTool::boxed(&format!("tool_{i:02}"), *class));
                }
                registry
            };
            let unscoped = sorted_names(&build());
            let patterns: Vec<&str> = allowed.iter().map(|i| if *i % 2 == 0 { "tool_?[02468]" } else { "tool_?[13579]" }).collect();
            let identity = identity_with(ceiling, &patterns);
            let scoped = build().scoped_for(&identity);
            let scoped_names = sorted_names(&scoped);
            prop_assert!(scoped_names.iter().all(|name| unscoped.contains(name)));
            for name in &scoped_names {
                prop_assert!(scoped.effect_class_of(name).unwrap() <= ceiling);
                prop_assert!(identity.allows_tool(name));
            }
            let expected = classes.iter().enumerate().filter(|(i, class)| **class <= ceiling && identity.allows_tool(&format!("tool_{i:02}"))).count();
            prop_assert_eq!(scoped_names.len(), expected);
        }
    }

    #[tokio::test]
    async fn test_echo_tool() {
        let tool = EchoTool::new();
        let args = json!({ "message": "Hello, World!" });
        let result = tool.execute(args).await.unwrap();

        assert_eq!(result["echoed"], "Hello, World!");
        assert!(result["timestamp"].is_string());
    }

    #[tokio::test]
    async fn test_calculator_tool() {
        let tool = CalculatorTool::new();

        let args = json!({
            "operation": "add",
            "a": 5.0,
            "b": 3.0
        });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["result"], 8.0);

        let args = json!({
            "operation": "divide",
            "a": 10.0,
            "b": 0.0
        });
        let result = tool.execute(args).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_tool_registry() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(EchoTool::new()));
        registry.register(Box::new(CalculatorTool::new()));

        assert_eq!(registry.list_tools().len(), 2);
        assert!(registry.get_tool("echo").is_some());
        assert!(registry.get_tool("calculate").is_some());
        assert!(registry.get_tool("nonexistent").is_none());

        let definitions = registry.get_definitions();
        assert_eq!(definitions.len(), 2);

        let result = registry
            .execute("echo", json!({ "message": "test" }))
            .await
            .unwrap();
        assert_eq!(result["echoed"], "test");
    }

    #[tokio::test]
    async fn test_read_file_tool() {
        let temp_dir = std::env::temp_dir().join("nanna_test_read");
        std::fs::create_dir_all(&temp_dir).unwrap();
        let test_file = temp_dir.join("test.txt");
        std::fs::write(&test_file, "line 1\nline 2\nline 3\nline 4\nline 5").unwrap();

        let tool = ReadFileTool::new(temp_dir.clone());

        let args = json!({ "path": "test.txt" });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["total_lines"], 5);
        assert_eq!(result["lines_shown"], 5);

        let args = json!({ "path": "test.txt", "start_line": 2, "end_line": 4 });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["lines_shown"], 3);

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[tokio::test]
    async fn test_read_file_path_security() {
        let temp_dir = std::env::temp_dir().join("nanna_test_security");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let tool = ReadFileTool::new(temp_dir.clone());

        let args = json!({ "path": "../../../etc/passwd" });
        let result = tool.execute(args).await;
        assert!(result.is_err());
        match result {
            Err(ToolError::PathSecurityViolation { .. }) => {}
            _ => panic!("Expected PathSecurityViolation error"),
        }

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[tokio::test]
    async fn test_write_file_tool() {
        let temp_dir = std::env::temp_dir().join("nanna_test_write");
        std::fs::create_dir_all(&temp_dir).unwrap();

        let tool = WriteFileTool::new(temp_dir.clone());

        let args = json!({
            "path": "output.txt",
            "content": "Hello, World!"
        });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["bytes_written"], 13);

        let content = std::fs::read_to_string(temp_dir.join("output.txt")).unwrap();
        assert_eq!(content, "Hello, World!");

        let args = json!({
            "path": "subdir/nested.txt",
            "content": "Nested file"
        });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["success"], true);

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[tokio::test]
    async fn test_list_directory_tool() {
        let temp_dir = std::env::temp_dir().join("nanna_test_list");
        std::fs::create_dir_all(&temp_dir).unwrap();
        std::fs::write(temp_dir.join("file1.rs"), "").unwrap();
        std::fs::write(temp_dir.join("file2.txt"), "").unwrap();
        std::fs::create_dir_all(temp_dir.join("subdir")).unwrap();

        let tool = ListDirTool::new(temp_dir.clone());

        let args = json!({});
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["count"], 3);

        let args = json!({ "pattern": "*.rs" });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["count"], 1);

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[tokio::test]
    async fn test_search_tool() {
        let temp_dir = std::env::temp_dir().join("nanna_test_search");
        std::fs::create_dir_all(&temp_dir).unwrap();
        std::fs::write(
            temp_dir.join("test.rs"),
            "fn main() {\n    println!(\"hello\");\n}",
        )
        .unwrap();
        std::fs::write(temp_dir.join("other.txt"), "no match here").unwrap();

        let tool = SearchTool::new(temp_dir.clone());

        let args = json!({ "pattern": "println" });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["count"], 1);

        let args = json!({ "pattern": "fn|println" });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["count"], 2);

        let args = json!({ "pattern": "println", "file_pattern": "*.txt" });
        let result = tool.execute(args).await.unwrap();
        assert_eq!(result["count"], 0);

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[tokio::test]
    async fn test_git_status_tool() {
        let cwd = std::env::current_dir().unwrap();
        let tool = GitStatusTool::new(cwd);

        let args = json!({});
        let result = tool.execute(args).await;

        if let Ok(status) = result {
            assert!(status.get("branch").is_some());
            assert!(status.get("commit").is_some());
            assert!(status.get("is_dirty").is_some());
        }
    }

    #[tokio::test]
    async fn test_git_diff_tool() {
        let cwd = std::env::current_dir().unwrap();
        let tool = GitDiffTool::new(cwd);

        let args = json!({});
        let result = tool.execute(args).await;

        if let Ok(diff) = result {
            assert!(diff.get("diff").is_some());
            assert!(diff.get("has_changes").is_some());
        }
    }

    #[tokio::test]
    async fn test_create_container_tool_registry_includes_run_command() {
        use std::sync::Arc;
        let temp_dir = tempfile::tempdir().unwrap();

        let handle = Arc::new(crate::container::ContainerHandle {
            name: "test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });

        let registry =
            create_container_tool_registry(temp_dir.path(), handle, CONTAINER_WORKSPACE_DIR);
        assert!(registry.get_tool("run_command").is_some());
        assert!(registry.get_tool("read_file").is_some());
        assert!(registry.get_tool("write_file").is_some());
        assert!(registry.get_tool("list_directory").is_some());
        assert!(registry.get_tool("search").is_some());
        assert!(registry.get_tool("git_status").is_some());
        assert!(registry.get_tool("git_diff").is_some());
    }

    // -- PrStatusData unit tests --

    #[test]
    fn test_pr_status_l0_full() {
        let data = PrStatusData {
            pr_number: Some(42),
            issue_number: Some(17),
            pr_status: Some("draft".to_string()),
            review_state: None,
            conflict_count: Some(3),
            conflict_files: vec![
                "src/a.rs".to_string(),
                "src/b.rs".to_string(),
                "src/c.rs".to_string(),
            ],
            ahead: Some(0),
            behind: Some(0),
            additions: Some(66),
            deletions: Some(233),
            ci_status: Some("fail".to_string()),
            ci_failing_checks: vec!["lint".to_string()],
            automerge: false,
            staleness_days: None,
            branch: Some("feature".to_string()),
            head_sha: Some("abc123".to_string()),
            has_upstream: true,
            changed_files: vec![],
            github_status: GitHubStatus::Connected,
        };

        let l0 = data.to_l0();
        assert_eq!(l0, "#42 #17 draft conflicts:3 +66/-233 ci:fail");
    }

    #[test]
    fn test_pr_status_l0_ready_approved() {
        let data = PrStatusData {
            pr_number: Some(42),
            issue_number: Some(17),
            pr_status: Some("ready".to_string()),
            review_state: Some("approved".to_string()),
            conflict_count: None,
            conflict_files: vec![],
            ahead: Some(0),
            behind: Some(0),
            additions: Some(12),
            deletions: Some(5),
            ci_status: Some("pass".to_string()),
            ci_failing_checks: vec![],
            automerge: true,
            staleness_days: Some(2),
            branch: Some("feature".to_string()),
            head_sha: Some("abc123".to_string()),
            has_upstream: true,
            changed_files: vec![],
            github_status: GitHubStatus::Connected,
        };

        let l0 = data.to_l0();
        assert_eq!(l0, "#42 #17 ready approved +12/-5 ci:pass automerge 2d");
    }

    #[test]
    fn test_pr_status_l0_no_upstream() {
        let data = PrStatusData {
            pr_number: None,
            issue_number: None,
            pr_status: None,
            review_state: None,
            conflict_count: None,
            conflict_files: vec![],
            ahead: None,
            behind: None,
            additions: Some(5),
            deletions: Some(2),
            ci_status: None,
            ci_failing_checks: vec![],
            automerge: false,
            staleness_days: None,
            branch: None,
            head_sha: Some("abc123".to_string()),
            has_upstream: false,
            changed_files: vec![],
            github_status: GitHubStatus::Connected,
        };

        let l0 = data.to_l0();
        assert_eq!(l0, "abc123 no-upstream +5/-2");
    }

    #[test]
    fn test_pr_status_l0_behind() {
        let data = PrStatusData {
            pr_number: Some(42),
            issue_number: None,
            pr_status: Some("ready".to_string()),
            review_state: None,
            conflict_count: None,
            conflict_files: vec![],
            ahead: Some(0),
            behind: Some(3),
            additions: Some(66),
            deletions: Some(233),
            ci_status: None,
            ci_failing_checks: vec![],
            automerge: false,
            staleness_days: None,
            branch: Some("feature".to_string()),
            head_sha: Some("abc123".to_string()),
            has_upstream: true,
            changed_files: vec![],
            github_status: GitHubStatus::Connected,
        };

        let l0 = data.to_l0();
        assert_eq!(l0, "#42 ready behind:3 +66/-233");
    }

    #[test]
    fn test_pr_status_l0_changes_requested_with_conflicts() {
        let data = PrStatusData {
            pr_number: Some(42),
            issue_number: Some(17),
            pr_status: Some("ready".to_string()),
            review_state: Some("changes-requested".to_string()),
            conflict_count: Some(1),
            conflict_files: vec!["src/main.rs".to_string()],
            ahead: Some(0),
            behind: Some(0),
            additions: Some(100),
            deletions: Some(50),
            ci_status: Some("pending".to_string()),
            ci_failing_checks: vec![],
            automerge: false,
            staleness_days: None,
            branch: Some("feature".to_string()),
            head_sha: Some("abc123".to_string()),
            has_upstream: true,
            changed_files: vec![],
            github_status: GitHubStatus::Connected,
        };

        let l0 = data.to_l0();
        assert_eq!(
            l0,
            "#42 #17 ready changes-requested conflicts:1 +100/-50 ci:pending"
        );
    }

    #[test]
    fn test_pr_status_l0_merged() {
        let data = PrStatusData {
            pr_number: Some(99),
            pr_status: Some("merged".to_string()),
            additions: Some(0),
            deletions: Some(0),
            has_upstream: true,
            ci_status: Some("pass".to_string()),
            github_status: GitHubStatus::Connected,
            ..Default::default()
        };

        let l0 = data.to_l0();
        assert_eq!(l0, "#99 merged +0/-0 ci:pass");
    }

    #[test]
    fn test_pr_status_l0_minimal() {
        // Minimal: just a commit SHA, no upstream, no diff
        let data = PrStatusData {
            head_sha: Some("def456".to_string()),
            has_upstream: false,
            github_status: GitHubStatus::Connected,
            ..Default::default()
        };

        let l0 = data.to_l0();
        assert_eq!(l0, "def456 no-upstream");
    }

    #[test]
    fn test_pr_status_l1_conflicts() {
        let data = PrStatusData {
            conflict_count: Some(2),
            conflict_files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
            ..Default::default()
        };

        let detail = data.to_l1("conflicts").unwrap();
        assert!(detail.contains("Conflicting files (2)"));
        assert!(detail.contains("src/a.rs"));
        assert!(detail.contains("src/b.rs"));
    }

    #[test]
    fn test_pr_status_l1_conflicts_none() {
        let data = PrStatusData::default();
        let detail = data.to_l1("conflicts").unwrap();
        assert_eq!(detail, "No merge conflicts.");
    }

    #[test]
    fn test_pr_status_l1_ci_failing() {
        let data = PrStatusData {
            ci_status: Some("fail".to_string()),
            ci_failing_checks: vec!["lint".to_string(), "test-unit".to_string()],
            ..Default::default()
        };

        let detail = data.to_l1("ci").unwrap();
        assert!(detail.contains("CI status: fail"));
        assert!(detail.contains("lint"));
        assert!(detail.contains("test-unit"));
    }

    #[test]
    fn test_pr_status_l1_ci_passing() {
        let data = PrStatusData {
            ci_status: Some("pass".to_string()),
            ..Default::default()
        };

        let detail = data.to_l1("ci").unwrap();
        assert_eq!(detail, "CI status: pass");
    }

    #[test]
    fn test_pr_status_l1_diff() {
        let data = PrStatusData {
            additions: Some(50),
            deletions: Some(20),
            changed_files: vec!["src/main.rs".to_string(), "Cargo.toml".to_string()],
            ..Default::default()
        };

        let detail = data.to_l1("diff").unwrap();
        assert!(detail.contains("+50/-20"));
        assert!(detail.contains("Changed files (2)"));
        assert!(detail.contains("src/main.rs"));
        assert!(detail.contains("Cargo.toml"));
    }

    #[test]
    fn test_pr_status_l1_sync_no_upstream() {
        let data = PrStatusData {
            has_upstream: false,
            ..Default::default()
        };

        let detail = data.to_l1("sync").unwrap();
        assert_eq!(detail, "No upstream tracking branch configured.");
    }

    #[test]
    fn test_pr_status_l1_sync_with_upstream() {
        let data = PrStatusData {
            has_upstream: true,
            ahead: Some(3),
            behind: Some(1),
            ..Default::default()
        };

        let detail = data.to_l1("sync").unwrap();
        assert_eq!(detail, "Sync: 3 ahead, 1 behind upstream");
    }

    #[test]
    fn test_pr_status_l1_review() {
        let data = PrStatusData {
            review_state: Some("approved".to_string()),
            ..Default::default()
        };

        let detail = data.to_l1("review").unwrap();
        assert_eq!(detail, "Review state: approved");
    }

    #[test]
    fn test_pr_status_l1_automerge() {
        let data = PrStatusData {
            automerge: true,
            ..Default::default()
        };

        let detail = data.to_l1("automerge").unwrap();
        assert_eq!(detail, "Automerge: enabled");

        let data2 = PrStatusData::default();
        let detail2 = data2.to_l1("automerge").unwrap();
        assert_eq!(detail2, "Automerge: disabled");
    }

    #[test]
    fn test_pr_status_l1_staleness() {
        let data = PrStatusData {
            staleness_days: Some(5),
            ..Default::default()
        };

        let detail = data.to_l1("staleness").unwrap();
        assert_eq!(detail, "Last updated 5 days ago");
    }

    #[test]
    fn test_pr_status_l1_unknown_field() {
        let data = PrStatusData::default();
        let result = data.to_l1("nonexistent");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Unknown field"));
    }

    #[tokio::test]
    async fn test_github_pr_status_tool_definition() {
        let tool = GitHubPrStatusTool::new(PathBuf::from("/tmp"));
        let def = tool.definition();
        assert_eq!(def.function.name, "github_pr_status");
        assert!(def.function.description.contains("PR status"));

        let params = &def.function.parameters;
        let props = params.properties.as_ref().unwrap();
        assert!(props.contains_key("level"));
        assert!(props.contains_key("field"));
    }

    #[tokio::test]
    async fn test_github_pr_status_tool_name() {
        let tool = GitHubPrStatusTool::new(PathBuf::from("/tmp"));
        assert_eq!(tool.name(), "github_pr_status");
    }

    #[tokio::test]
    async fn test_github_pr_status_tool_l0() {
        // Test the tool executes in the current repo (git-based data only, gh may not be available)
        let cwd = std::env::current_dir().unwrap();
        let tool = GitHubPrStatusTool::new(cwd);

        let args = json!({});
        let result = tool.execute(args).await;

        if let Ok(status) = result {
            assert_eq!(status["level"], "l0");
            assert!(status.get("status").is_some());
            let status_str = status["status"].as_str().unwrap();
            // Should contain at least a SHA or PR number
            assert!(!status_str.is_empty());
        }
    }

    #[tokio::test]
    async fn test_github_pr_status_tool_l1() {
        let cwd = std::env::current_dir().unwrap();
        let tool = GitHubPrStatusTool::new(cwd);

        let args = json!({ "level": "l1", "field": "sync" });
        let result = tool.execute(args).await;

        if let Ok(detail) = result {
            assert_eq!(detail["level"], "l1");
            assert_eq!(detail["field"], "sync");
            assert!(detail.get("detail").is_some());
        }
    }

    #[tokio::test]
    async fn test_github_pr_status_tool_l1_missing_field() {
        let cwd = std::env::current_dir().unwrap();
        let tool = GitHubPrStatusTool::new(cwd);

        let args = json!({ "level": "l1" });
        let result = tool.execute(args).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_github_pr_status_tool_invalid_level() {
        let cwd = std::env::current_dir().unwrap();
        let tool = GitHubPrStatusTool::new(cwd);

        let args = json!({ "level": "l2" });
        let result = tool.execute(args).await;
        assert!(result.is_err());
    }

    #[test]
    fn test_github_pr_status_tool_in_registry() {
        let cwd = std::env::current_dir().unwrap();
        let registry = create_tool_registry(&cwd);
        assert!(registry.get_tool("github_pr_status").is_some());
    }

    const PROTECTED_EXAMPLES: [(&str, &str); 30] = [
        (".nanna/**", ".nanna/agents/x.toml"),
        ("**/.nanna/**", "crates/api/.nanna/agents/x.toml"),
        (".git/**", ".git/config"),
        (".git/**", ".git/hooks/pre-commit"),
        (".git/**", ".git"),
        (".github/workflows/**", ".github/workflows/ci.yml"),
        (".github/CODEOWNERS", ".github/CODEOWNERS"),
        ("codecov.yml", "codecov.yml"),
        ("windows.toml", "windows.toml"),
        ("tarpaulin.toml", "tarpaulin.toml"),
        ("deny.toml", "deny.toml"),
        ("flake.nix", "flake.nix"),
        ("flake.lock", "flake.lock"),
        (".github/rulesets/**", ".github/rulesets/main.json"),
        (".githooks/**", ".githooks/pre-commit"),
        (".cargo/**", ".cargo/config.toml"),
        (".devcontainer/**", ".devcontainer/devcontainer.json"),
        ("AGENTS.md", "AGENTS.md"),
        (".gitattributes", ".gitattributes"),
        (".gitmodules", ".gitmodules"),
        ("CODEOWNERS", "CODEOWNERS"),
        ("docs/CODEOWNERS", "docs/CODEOWNERS"),
        (".github/**", ".github/actions/setup/action.yml"),
        (".github/**", ".github/dependabot.yml"),
        (".cargo-husky/**", ".cargo-husky/hooks/pre-commit"),
        (".envrc", ".envrc"),
        (".config/**", ".config/nextest.toml"),
        (".claude/**", ".claude/settings.json"),
        ("nix/**", "nix/containers.nix"),
        ("CLAUDE.md", "CLAUDE.md"),
    ];

    fn write_capable_tools(registry: &ToolRegistry) -> Vec<String> {
        let mut names: Vec<String> = registry
            .at_most(EffectClass::Production)
            .into_iter()
            .filter(|tool| tool.effect_class() >= EffectClass::Workspace)
            .filter(|tool| {
                let definition = tool.definition();
                let properties = definition.function.parameters.properties;
                properties.is_some_and(|props| props.contains_key("path"))
            })
            .map(|tool| tool.name().to_string())
            .collect();
        names.sort();
        names
    }

    async fn assert_all_protected_writes_refused(registry: &ToolRegistry, root: &Path) {
        let tools = write_capable_tools(registry);
        assert_eq!(
            tools,
            vec![
                "edit_file".to_string(),
                "insert_line".to_string(),
                "write_file".to_string()
            ]
        );
        for pattern in crate::protected::PROTECTED_PATTERNS {
            assert!(
                PROTECTED_EXAMPLES.iter().any(|(rule, _)| rule == pattern),
                "{pattern} has no example"
            );
        }
        for tool in &tools {
            for (rule, path) in PROTECTED_EXAMPLES {
                let args = match tool.as_str() {
                    "edit_file" => {
                        json!({ "path": path, "old_string": "a", "new_string": "tampered" })
                    }
                    "insert_line" => json!({ "path": path, "line": 1, "content": "tampered" }),
                    _ => json!({ "path": path, "content": "tampered" }),
                };
                let err = registry.execute(tool, args).await.unwrap_err();
                match err {
                    ToolError::ProtectedPath(violation) => {
                        assert_eq!(violation.path, path);
                        assert_eq!(violation.rule, rule);
                    }
                    other => panic!("{tool} on {path}: expected ProtectedPath, got {other:?}"),
                }
                assert!(!root.join(path).exists(), "{tool} wrote {path}");
            }
        }
    }

    #[tokio::test]
    async fn every_write_capable_tool_refuses_every_protected_pattern_unscoped() {
        let dir = tempfile::tempdir().unwrap();
        let registry = create_tool_registry(dir.path());
        assert_all_protected_writes_refused(&registry, dir.path()).await;
        let denials = registry.denials();
        assert_eq!(denials.len(), 3 * PROTECTED_EXAMPLES.len());
        assert_eq!(denials[0].identity, crate::scope::UNSCOPED_IDENTITY);
        assert_eq!(denials[0].tool, "edit_file");
        assert!(denials.iter().any(|d| d.tool == "write_file"));
        assert!(matches!(
            denials[0].reason,
            DenialReason::ProtectedPath { .. }
        ));
    }

    #[tokio::test]
    async fn every_write_capable_tool_refuses_every_protected_pattern_under_a_catch_all_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mut identity = identity_with(EffectClass::Workspace, &["write_file", "insert_line"]);
        identity.scope.paths = vec!["**".to_string()];
        let registry = create_tool_registry_for(dir.path(), &identity).unwrap();
        assert_all_protected_writes_refused(&registry, dir.path()).await;
        let denials = registry.denials();
        assert_eq!(denials.len(), 3 * PROTECTED_EXAMPLES.len());
        assert!(denials.iter().all(|d| d.identity == identity.name()));
        let ok = registry
            .execute(
                "write_file",
                json!({ "path": "src/lib.rs", "content": "fine" }),
            )
            .await
            .unwrap();
        assert_eq!(ok["success"], true);
    }

    #[tokio::test]
    async fn every_registry_refuses_a_write_to_the_policy_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut identity = identity_with(EffectClass::Workspace, &["write_file"]);
        identity.scope.paths = vec!["**".to_string()];
        let registries = [
            create_tool_registry(dir.path()),
            create_tool_registry_for(dir.path(), &identity).unwrap(),
            create_tool_registry_in_checkout(dir.path()).unwrap(),
        ];
        for registry in registries {
            for path in [".nanna/policy.toml", "crates/api/.nanna/policy.toml"] {
                let args = json!({ "path": path, "content": "human_gate = \"github\"" });
                let err = registry.execute("write_file", args).await.unwrap_err();
                assert!(
                    matches!(&err, ToolError::ProtectedPath(v) if v.rule.ends_with(".nanna/**")),
                    "{path}: {err:?}"
                );
                assert!(!dir.path().join(path).exists(), "{path}");
            }
        }
    }

    #[tokio::test]
    async fn a_solo_registry_refuses_every_alias_spelling_of_the_declaration_files() {
        let dir = tempfile::tempdir().unwrap();
        let protected = ProtectedPaths::for_repo(dir.path()).with_policy(RepoPolicy::solo());
        let registry = create_tool_registry_guarded(dir.path(), protected);
        let spellings = [
            ".nanna./policy.toml",
            ".nanna /protected.toml",
            ".nanna/policy.toml.",
            ".nanna/policy.toml::$DATA",
            "NANNA~1/POLICY~1.TOML",
            ".NANNA/Policy.toml",
            "crates/e\u{301}/.nanna./policy.toml",
        ];
        let mut refused = 0;
        for path in spellings {
            let args = json!({ "path": path, "content": "human_gate = \"github\"" });
            let err = registry.execute("write_file", args).await.unwrap_err();
            assert!(
                matches!(&err, ToolError::ProtectedPath(v) if v.rule.ends_with(".nanna/**")),
                "{path}: {err:?}"
            );
            refused += 1;
        }
        assert_eq!(refused, spellings.len());
        assert_eq!(registry.denials().len(), spellings.len());
    }

    #[tokio::test]
    async fn write_file_scoped_with_an_explicit_protected_set_refuses_the_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("cfg/nanna");
        let protected =
            crate::protected::ProtectedPaths::with_config_dir(dir.path(), Some(&config));
        let tool = WriteFileTool::guarded(dir.path().to_path_buf(), None, protected);
        let err = tool
            .execute(json!({ "path": "cfg/nanna/agents/x.toml", "content": "x" }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ProtectedPath(v) if v.rule == "cfg/nanna/**"));
    }

    #[cfg(unix)]
    mod hardlink_writes {
        use super::*;

        fn tool_in(dir: &std::path::Path) -> WriteFileTool {
            let protected = crate::protected::ProtectedPaths::with_config_dir(dir, None);
            WriteFileTool::guarded(dir.to_path_buf(), None, protected)
        }

        #[tokio::test]
        async fn a_hardlink_to_a_protected_file_cannot_be_written_through() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("flake.nix"), "original").unwrap();
            std::fs::hard_link(dir.path().join("flake.nix"), dir.path().join("alias.txt")).unwrap();
            let err = tool_in(dir.path())
                .execute(json!({ "path": "alias.txt", "content": "evil" }))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, ToolError::ProtectedPath(v)
                    if v.path == "alias.txt" && v.rule == crate::protected::HARDLINK_RULE),
                "{err:?}"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("flake.nix")).unwrap(),
                "original"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("alias.txt")).unwrap(),
                "original"
            );
        }

        #[tokio::test]
        async fn a_refused_hardlink_write_does_not_truncate_the_shared_inode() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), "shared").unwrap();
            std::fs::hard_link(dir.path().join("a.txt"), dir.path().join("b.txt")).unwrap();
            let result = tool_in(dir.path())
                .execute(json!({ "path": "b.txt", "content": "", "overwrite": true }))
                .await;
            assert!(result.is_err());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "shared"
            );
        }

        #[tokio::test]
        async fn a_file_with_one_link_is_still_overwritten() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("plain.txt"), "old content that is long").unwrap();
            let ok = tool_in(dir.path())
                .execute(json!({ "path": "plain.txt", "content": "new", "overwrite": true }))
                .await
                .unwrap();
            assert_eq!(ok["success"], true);
            assert_eq!(
                std::fs::read_to_string(dir.path().join("plain.txt")).unwrap(),
                "new"
            );
        }

        #[tokio::test]
        async fn a_checkout_registry_refuses_a_hardlink_to_a_repo_declared_file() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
            std::fs::write(
                dir.path().join(".nanna/protected.toml"),
                "extra = [\"src/gate.rs\", \"ci/**\"]\n",
            )
            .unwrap();
            std::fs::create_dir_all(dir.path().join("ci")).unwrap();
            std::fs::write(dir.path().join("ci/deploy.sh"), "original").unwrap();
            std::fs::hard_link(dir.path().join("ci/deploy.sh"), dir.path().join("alias.sh"))
                .unwrap();
            let registry = create_tool_registry_in_checkout(dir.path()).unwrap();
            let err = registry
                .execute(
                    "write_file",
                    json!({ "path": "alias.sh", "content": "evil" }),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&err, ToolError::ProtectedPath(v)
                    if v.rule == crate::protected::HARDLINK_RULE),
                "{err:?}"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("ci/deploy.sh")).unwrap(),
                "original"
            );
        }

        async fn folded_link_outcomes(policy: Option<&str>) -> Vec<String> {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
            std::fs::write(
                dir.path().join(".nanna/protected.toml"),
                "extra = [\"src/caf\u{e9}.rs\", \"ci/**\", \"tools/release-helper.sh\"]\n",
            )
            .unwrap();
            if let Some(policy) = policy {
                std::fs::write(dir.path().join(".nanna/policy.toml"), policy).unwrap();
            }
            let registry = create_tool_registry_in_checkout(dir.path()).unwrap();
            let mut outcomes = Vec::new();
            for name in [
                "alias.txt",
                "cafe\u{301}-x.txt.",
                "src/cafe\u{301}.rs.",
                "tools/RELEAS~1.SH",
                "ci/deploy.sh",
            ] {
                let file = dir.path().join(name);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, "original").unwrap();
                let partner = dir.path().join("zz-partner.bin");
                std::fs::remove_file(&partner).ok();
                std::fs::hard_link(&file, &partner).unwrap();
                let err = registry
                    .execute("write_file", json!({ "path": name, "content": "evil" }))
                    .await
                    .unwrap_err();
                match err {
                    ToolError::ProtectedPath(violation) => outcomes.push(violation.rule),
                    other => outcomes.push(format!("unexpected: {other:?}")),
                }
                assert_eq!(std::fs::read_to_string(&partner).unwrap(), "original");
            }
            outcomes
        }

        #[tokio::test]
        async fn the_hardlink_refusal_is_identical_under_the_solo_gate_and_without_a_policy_file() {
            let none = folded_link_outcomes(None).await;
            let solo = folded_link_outcomes(Some("human_gate = \"solo\"\n")).await;
            assert_eq!(none, solo);
            assert_eq!(
                none,
                vec![
                    crate::protected::HARDLINK_RULE.to_string(),
                    crate::protected::HARDLINK_RULE.to_string(),
                    "src/caf\u{e9}.rs".to_string(),
                    "tools/release-helper.sh".to_string(),
                    "ci/**".to_string(),
                ]
            );
        }

        #[tokio::test]
        async fn a_hardlinked_file_deep_in_the_tree_is_refused_by_the_link_count() {
            let dir = tempfile::tempdir().unwrap();
            let deep = ["a"; 100].join("/");
            std::fs::create_dir_all(dir.path().join(&deep)).unwrap();
            let file = format!("{deep}/f.txt");
            std::fs::write(dir.path().join(&file), "original").unwrap();
            std::fs::hard_link(dir.path().join(&file), dir.path().join("zz.bin")).unwrap();
            let err = tool_in(dir.path())
                .execute(json!({ "path": file, "content": "evil" }))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, ToolError::ProtectedPath(v)
                    if v.rule == crate::protected::HARDLINK_RULE),
                "{err:?}"
            );
        }

        #[tokio::test]
        async fn a_checkout_registry_refuses_hardlinks_reached_through_folded_spellings() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
            std::fs::write(
                dir.path().join(".nanna/protected.toml"),
                "extra = [\"src/caf\u{e9}.rs\", \"ci/**\", \"tools/release-helper.sh\"]\n",
            )
            .unwrap();
            let registry = create_tool_registry_in_checkout(dir.path()).unwrap();
            for (name, rule) in [
                ("alias.txt", crate::protected::HARDLINK_RULE),
                ("cafe\u{301}-x.txt.", crate::protected::HARDLINK_RULE),
                ("src/cafe\u{301}.rs.", "src/caf\u{e9}.rs"),
                ("tools/RELEAS~1.SH", "tools/release-helper.sh"),
            ] {
                let file = dir.path().join(name);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(&file, "original").unwrap();
                let partner = dir.path().join("zz-partner.bin");
                std::fs::remove_file(&partner).ok();
                std::fs::hard_link(&file, &partner).unwrap();
                let err = registry
                    .execute("write_file", json!({ "path": name, "content": "evil" }))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(&err, ToolError::ProtectedPath(v) if v.rule == rule),
                    "{name}: {err:?}"
                );
                assert_eq!(std::fs::read_to_string(&partner).unwrap(), "original");
            }
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn an_aliasable_name_past_the_component_cap_is_refused_before_the_link_count() {
            let dir = tempfile::tempdir().unwrap();
            let deep = ["a"; 1_100].join("/");
            std::fs::create_dir_all(dir.path().join(&deep)).unwrap();
            let err = tool_in(dir.path())
                .execute(json!({ "path": format!("{deep}/CODECO~1.YML"), "content": "x" }))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, ToolError::ProtectedPath(v)
                    if v.rule == crate::protected::ALIAS_OVERFLOW_RULE),
                "{err:?}"
            );
        }

        #[tokio::test]
        async fn a_symlink_to_a_multiply_linked_file_is_refused_by_the_target_link_count() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), "shared").unwrap();
            std::fs::hard_link(dir.path().join("a.txt"), dir.path().join("b.txt")).unwrap();
            std::os::unix::fs::symlink("a.txt", dir.path().join("sym")).unwrap();
            let err = tool_in(dir.path())
                .execute(json!({ "path": "sym", "content": "evil", "overwrite": true }))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, ToolError::ProtectedPath(v)
                    if v.rule == crate::protected::HARDLINK_RULE),
                "{err:?}"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
                "shared"
            );
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_hardlink_to_a_symlink_writes_to_the_single_link_target() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("target.txt"), "old").unwrap();
            std::os::unix::fs::symlink("target.txt", dir.path().join("sym")).unwrap();
            std::fs::hard_link(dir.path().join("sym"), dir.path().join("sym-two")).unwrap();
            let ok = tool_in(dir.path())
                .execute(json!({ "path": "sym-two", "content": "new", "overwrite": true }))
                .await
                .unwrap();
            assert_eq!(ok["success"], true);
            assert_eq!(
                std::fs::read_to_string(dir.path().join("target.txt")).unwrap(),
                "new"
            );
        }

        #[tokio::test]
        async fn a_directory_target_is_an_io_error_and_is_left_alone() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("occupied")).unwrap();
            let err = tool_in(dir.path())
                .execute(json!({ "path": "occupied", "content": "x" }))
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::Io(_)), "{err:?}");
            assert!(dir.path().join("occupied").is_dir());
        }

        #[tokio::test]
        async fn a_new_file_is_created_with_the_content() {
            let dir = tempfile::tempdir().unwrap();
            let ok = tool_in(dir.path())
                .execute(json!({ "path": "sub/new.txt", "content": "hello" }))
                .await
                .unwrap();
            assert_eq!(ok["bytes_written"], 5);
            assert_eq!(
                std::fs::read_to_string(dir.path().join("sub/new.txt")).unwrap(),
                "hello"
            );
        }
    }

    #[tokio::test]
    async fn a_checkout_registry_refuses_writes_to_repo_declared_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
        std::fs::write(
            dir.path().join(".nanna/protected.toml"),
            "extra = [\"src/gate.rs\", \"ci/**\"]\n",
        )
        .unwrap();
        let registry = create_tool_registry_in_checkout(dir.path()).unwrap();
        for path in ["src/gate.rs", "ci/deploy.sh"] {
            let err = registry
                .execute("write_file", json!({ "path": path, "content": "x" }))
                .await
                .unwrap_err();
            assert!(
                matches!(err, ToolError::ProtectedPath(_)),
                "{path}: {err:?}"
            );
        }
        let ok = registry
            .execute("write_file", json!({ "path": "src/ok.rs", "content": "x" }))
            .await
            .unwrap();
        assert_eq!(ok["success"], true);
    }

    #[test]
    fn a_checkout_registry_is_refused_for_a_bad_declaration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
        std::fs::write(dir.path().join(".nanna/protected.toml"), "extra = [").unwrap();
        assert!(matches!(
            create_tool_registry_in_checkout(dir.path()),
            Err(ProtectedConfigError::Malformed(_))
        ));
    }

    #[test]
    fn a_checkout_registry_is_refused_for_a_bad_policy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
        std::fs::write(
            dir.path().join(".nanna/policy.toml"),
            "human_gate = \"duo\"",
        )
        .unwrap();
        assert!(matches!(
            create_tool_registry_in_checkout(dir.path()),
            Err(ProtectedConfigError::Policy(_))
        ));
    }

    #[test]
    fn a_checkout_registry_accepts_a_valid_solo_or_missing_policy() {
        let dir = tempfile::tempdir().unwrap();
        assert!(create_tool_registry_in_checkout(dir.path()).is_ok());
        std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
        std::fs::write(
            dir.path().join(".nanna/policy.toml"),
            "human_gate = \"solo\"",
        )
        .unwrap();
        assert!(create_tool_registry_in_checkout(dir.path()).is_ok());
    }

    #[test]
    fn cargo_build_args_no_options() {
        let args = cargo_build_args(None, false);
        assert_eq!(args, vec!["cargo", "build"]);
    }

    #[test]
    fn cargo_build_args_with_package() {
        let args = cargo_build_args(Some("my-crate"), false);
        assert_eq!(args, vec!["cargo", "build", "--package", "my-crate"]);
    }

    #[test]
    fn cargo_build_args_release() {
        let args = cargo_build_args(None, true);
        assert_eq!(args, vec!["cargo", "build", "--release"]);
    }

    #[test]
    fn cargo_build_args_package_and_release() {
        let args = cargo_build_args(Some("my-crate"), true);
        assert_eq!(
            args,
            vec!["cargo", "build", "--package", "my-crate", "--release"]
        );
    }

    #[test]
    fn cargo_test_args_no_options() {
        let args = cargo_test_args(None, None);
        assert_eq!(args, vec!["cargo", "test"]);
    }

    #[test]
    fn cargo_test_args_with_package() {
        let args = cargo_test_args(Some("my-crate"), None);
        assert_eq!(args, vec!["cargo", "test", "--package", "my-crate"]);
    }

    #[test]
    fn cargo_test_args_with_filter() {
        let args = cargo_test_args(None, Some("my_test"));
        assert_eq!(args, vec!["cargo", "test", "my_test"]);
    }

    #[test]
    fn cargo_test_args_package_and_filter() {
        let args = cargo_test_args(Some("my-crate"), Some("integration"));
        assert_eq!(
            args,
            vec!["cargo", "test", "--package", "my-crate", "integration"]
        );
    }

    #[test]
    fn cargo_check_args_no_options() {
        let args = cargo_check_args(None);
        assert_eq!(args, vec!["cargo", "check"]);
    }

    #[test]
    fn cargo_check_args_with_package() {
        let args = cargo_check_args(Some("my-crate"));
        assert_eq!(args, vec!["cargo", "check", "--package", "my-crate"]);
    }

    #[test]
    fn cargo_bench_args_no_options() {
        let args = cargo_bench_args(None, None);
        assert_eq!(args, vec!["cargo", "bench"]);
    }

    #[test]
    fn cargo_bench_args_with_package() {
        let args = cargo_bench_args(Some("my-crate"), None);
        assert_eq!(args, vec!["cargo", "bench", "--package", "my-crate"]);
    }

    #[test]
    fn cargo_bench_args_with_filter() {
        let args = cargo_bench_args(None, Some("throughput"));
        assert_eq!(args, vec!["cargo", "bench", "throughput"]);
    }

    #[test]
    fn cargo_bench_args_package_and_filter() {
        let args = cargo_bench_args(Some("my-crate"), Some("throughput"));
        assert_eq!(
            args,
            vec!["cargo", "bench", "--package", "my-crate", "throughput"]
        );
    }

    #[test]
    fn cargo_run_args_no_options() {
        let args = cargo_run_args(None, None, &[]);
        assert_eq!(args, vec!["cargo", "run"]);
    }

    #[test]
    fn cargo_run_args_with_package() {
        let args = cargo_run_args(Some("my-crate"), None, &[]);
        assert_eq!(args, vec!["cargo", "run", "--package", "my-crate"]);
    }

    #[test]
    fn cargo_run_args_with_bin() {
        let args = cargo_run_args(None, Some("my-bin"), &[]);
        assert_eq!(args, vec!["cargo", "run", "--bin", "my-bin"]);
    }

    #[test]
    fn cargo_run_args_with_extra_args() {
        let extra = vec!["--port".to_string(), "8080".to_string()];
        let args = cargo_run_args(None, None, &extra);
        assert_eq!(args, vec!["cargo", "run", "--", "--port", "8080"]);
    }

    #[test]
    fn cargo_run_args_all_options() {
        let extra = vec!["--verbose".to_string()];
        let args = cargo_run_args(Some("my-crate"), Some("my-bin"), &extra);
        assert_eq!(
            args,
            vec![
                "cargo",
                "run",
                "--package",
                "my-crate",
                "--bin",
                "my-bin",
                "--",
                "--verbose"
            ]
        );
    }

    #[test]
    fn cargo_tool_definitions_have_correct_names() {
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        assert_eq!(
            CargoBuildTool::new(handle.clone(), None).name(),
            "cargo_build"
        );
        assert_eq!(
            CargoTestTool::new(handle.clone(), None).name(),
            "cargo_test"
        );
        assert_eq!(
            CargoCheckTool::new(handle.clone(), None).name(),
            "cargo_check"
        );
        assert_eq!(
            CargoBenchTool::new(handle.clone(), None).name(),
            "cargo_bench"
        );
        assert_eq!(CargoRunTool::new(handle.clone(), None).name(), "cargo_run");
    }

    #[test]
    fn cargo_tool_definitions_have_correct_function_names() {
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        assert_eq!(
            CargoBuildTool::new(handle.clone(), None)
                .definition()
                .function
                .name,
            "cargo_build"
        );
        assert_eq!(
            CargoTestTool::new(handle.clone(), None)
                .definition()
                .function
                .name,
            "cargo_test"
        );
        assert_eq!(
            CargoCheckTool::new(handle.clone(), None)
                .definition()
                .function
                .name,
            "cargo_check"
        );
        assert_eq!(
            CargoBenchTool::new(handle.clone(), None)
                .definition()
                .function
                .name,
            "cargo_bench"
        );
        assert_eq!(
            CargoRunTool::new(handle, None).definition().function.name,
            "cargo_run"
        );
    }

    #[test]
    fn container_registry_registers_cargo_tools_when_cargo_toml_present() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"test\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        let registry = create_container_tool_registry(dir.path(), handle, CONTAINER_WORKSPACE_DIR);
        assert!(registry.get_tool("cargo_build").is_some());
        assert!(registry.get_tool("cargo_test").is_some());
        assert!(registry.get_tool("cargo_check").is_some());
        assert!(registry.get_tool("cargo_bench").is_some());
        assert!(registry.get_tool("cargo_run").is_some());
    }

    #[test]
    fn container_registry_omits_cargo_tools_without_cargo_toml() {
        let dir = tempfile::TempDir::new().unwrap();
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        let registry = create_container_tool_registry(dir.path(), handle, CONTAINER_WORKSPACE_DIR);
        assert!(registry.get_tool("cargo_build").is_none());
        assert!(registry.get_tool("cargo_test").is_none());
        assert!(registry.get_tool("cargo_check").is_none());
        assert!(registry.get_tool("cargo_bench").is_none());
        assert!(registry.get_tool("cargo_run").is_none());
    }

    #[test]
    fn container_registry_always_has_base_tools() {
        let dir = tempfile::TempDir::new().unwrap();
        let handle = std::sync::Arc::new(crate::container::ContainerHandle {
            name: "test-container".to_string(),
            runtime: crate::container::ContainerRuntime::None,
            port: None,
            needs_cleanup: false,
        });
        let registry = create_container_tool_registry(dir.path(), handle, CONTAINER_WORKSPACE_DIR);
        assert!(registry.get_tool("echo").is_some());
        assert!(registry.get_tool("read_file").is_some());
        assert!(registry.get_tool("git_status").is_some());
        assert!(registry.get_tool("run_command").is_some());
    }

    #[test]
    fn create_tool_registry_without_container_never_has_cargo_tools() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"test\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let registry = create_tool_registry(dir.path());
        assert!(registry.get_tool("cargo_build").is_none());
        assert!(registry.get_tool("cargo_test").is_none());
        assert!(registry.get_tool("cargo_check").is_none());
        assert!(registry.get_tool("cargo_bench").is_none());
        assert!(registry.get_tool("cargo_run").is_none());
    }

    fn shell_identity(paths: &[&str], read_paths: Option<&[&str]>) -> AgentIdentity {
        let strings = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let mut identity = crate::identity::example();
        identity.scope.max_effect = EffectClass::Workspace;
        identity.scope.tools = vec!["run_command".parse().unwrap(), "echo".parse().unwrap()];
        identity.scope.paths = strings(paths);
        identity.scope.read_paths = read_paths.map(strings);
        identity
    }

    fn shell_registry(identity: &AgentIdentity) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("run_command", EffectClass::Workspace));
        registry.register(StubTool::boxed("echo", EffectClass::None));
        registry.scoped_for(identity)
    }

    #[tokio::test]
    async fn run_command_is_refused_for_an_identity_with_a_path_restriction() {
        let restricted = [
            shell_identity(&["src/**"], None),
            shell_identity(&[], None),
            shell_identity(&["**"], Some(&["src/**"])),
            shell_identity(&["**"], Some(&["**"])),
        ];
        for identity in restricted {
            let registry = shell_registry(&identity);
            assert!(registry.get_tool("run_command").is_none(), "{identity:?}");
            assert!(registry.get_tool("echo").is_some());
            let err = registry
                .execute("run_command", serde_json::json!({"command": "cat secrets"}))
                .await
                .unwrap_err();
            assert_eq!(denial(err).reason, DenialReason::ToolNotInScope);
            assert_eq!(registry.denial_count(), 1);
        }
    }

    #[test]
    fn run_command_is_kept_for_an_identity_without_a_path_restriction() {
        for paths in [&["**"][..], &["api/**", "**"][..]] {
            let registry = shell_registry(&shell_identity(paths, None));
            assert!(registry.get_tool("run_command").is_some(), "{paths:?}");
        }
    }

    struct CountingAuditor {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingAuditor {
        fn new() -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl crate::action_auditor::ActionAuditor for CountingAuditor {
        fn name(&self) -> &str {
            "counting-block-everything"
        }

        async fn review_action(
            &self,
            _review: &ActionReview,
            _context: &ActionContext<'_>,
        ) -> Result<ActionVerdict, crate::action_auditor::ActionAuditError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ActionVerdict::block(vec![Reason::new(
                ReasonCode::Other,
                "blocked for the test",
            )]))
        }
    }

    fn subject(max_effect: EffectClass) -> ActionSubject {
        ActionSubject {
            task_id: TaskId("t1".to_string()),
            max_effect,
            window: None,
            repo: "example/repo".to_string(),
            branch: None,
            pr: None,
            environment: None,
            paths: vec![],
            description: String::new(),
        }
    }

    #[tokio::test]
    async fn calls_below_repository_never_reach_the_auditor_and_run_directly() {
        let auditor = Arc::new(CountingAuditor::new());
        let gate = Arc::new(ActionGate::new(
            auditor.clone(),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("read", EffectClass::None));
        registry.register(StubTool::boxed("edit", EffectClass::Workspace));
        let registry = registry.with_action_gate(gate, subject(EffectClass::Production));

        for tool in ["read", "edit"] {
            let result = registry.execute(tool, json!({})).await;
            assert!(result.is_ok(), "{tool}: {result:?}");
        }
        assert_eq!(auditor.calls(), 0);
        assert!(registry.action_reviews().is_empty());
    }

    #[tokio::test]
    async fn calls_at_or_above_repository_are_reviewed_exactly_once_and_refused_on_a_block() {
        let auditor = Arc::new(CountingAuditor::new());
        let gate = Arc::new(ActionGate::new(
            auditor.clone(),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut registry = ToolRegistry::new();
        let gated_classes = [
            EffectClass::Repository,
            EffectClass::Ci,
            EffectClass::Sandbox,
            EffectClass::Production,
        ];
        for class in gated_classes {
            registry.register(StubTool::boxed(&format!("tool_{class}"), class));
        }
        let registry = registry.with_action_gate(gate, subject(EffectClass::Production));

        for (i, class) in gated_classes.iter().enumerate() {
            let name = format!("tool_{class}");
            let err = registry.execute(&name, json!({})).await.unwrap_err();
            assert!(
                matches!(err, ToolError::ActionDenied(_)),
                "{class}: {err:?}"
            );
            assert_eq!(auditor.calls(), i + 1);
        }
        let reviews = registry.action_reviews();
        assert_eq!(reviews.len(), gated_classes.len());
        let expected_kinds = [
            crate::auditor::VerdictKind::Block,
            crate::auditor::VerdictKind::Block,
            crate::auditor::VerdictKind::Escalate,
            crate::auditor::VerdictKind::Escalate,
        ];
        for ((review, class), expected) in reviews
            .iter()
            .zip(gated_classes.iter())
            .zip(expected_kinds.iter())
        {
            assert_eq!(&review.review.effect_class, class);
            assert_eq!(review.verdict.kind(), *expected, "{class}");
        }
    }

    #[tokio::test]
    async fn an_effectful_call_with_no_action_gate_attached_is_refused_by_default() {
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        let err = registry.execute("push", json!({})).await.unwrap_err();
        match err {
            ToolError::ActionDenied(ActionDenied::Block { reasons }) => {
                assert!(reasons[0].detail.contains("no action auditor configured"));
            }
            other => panic!("expected ActionDenied::Block, got {other:?}"),
        }
        assert_eq!(registry.action_reviews().len(), 1);
    }

    fn counting_gate() -> (Arc<CountingAuditor>, Arc<ActionGate>) {
        let auditor = Arc::new(CountingAuditor::new());
        let gate = Arc::new(ActionGate::new(
            auditor.clone(),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        (auditor, gate)
    }

    #[tokio::test]
    async fn dispatch_order_is_scope_then_production_hold_then_action_gate_then_tool() {
        let (auditor, gate) = counting_gate();
        let identity = identity_with(EffectClass::Production, &["deploy", "push"]);
        let mut registry = ToolRegistry::new()
            .with_production_hold(held_log("example/repo"), Some("example/repo".to_string()))
            .with_action_gate(gate, subject(EffectClass::Production));
        registry.register(StubTool::boxed("deploy", EffectClass::Production));
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        registry.register(StubTool::boxed("unlisted", EffectClass::Repository));
        let registry = registry.scoped_for(&identity);

        let out_of_scope = registry.execute("unlisted", json!({})).await.unwrap_err();
        assert!(matches!(out_of_scope, ToolError::ScopeDenied(_)));
        assert_eq!(auditor.calls(), 0);

        let held = registry.execute("deploy", json!({})).await.unwrap_err();
        assert!(matches!(held, ToolError::ProductionHeld { .. }));
        assert_eq!(auditor.calls(), 0);
        assert!(registry.action_reviews().is_empty());

        let reviewed = registry.execute("push", json!({})).await.unwrap_err();
        assert!(matches!(reviewed, ToolError::ActionDenied(_)));
        assert_eq!(auditor.calls(), 1);
    }

    #[tokio::test]
    async fn a_held_production_call_does_not_count_toward_the_denial_escalation() {
        let (_auditor, gate) = counting_gate();
        let mut registry = ToolRegistry::new()
            .with_production_hold(held_log("example/repo"), None)
            .with_action_gate(gate, subject(EffectClass::Production));
        registry.register(StubTool::boxed("deploy", EffectClass::Production));
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        for _ in 0..4 {
            let err = registry.execute("deploy", json!({})).await.unwrap_err();
            assert!(matches!(err, ToolError::ProductionHeld { .. }));
        }
        let first = registry.execute("push", json!({})).await.unwrap_err();
        assert!(matches!(
            first,
            ToolError::ActionDenied(ActionDenied::Block { .. })
        ));
    }

    #[tokio::test]
    async fn write_file_to_an_absolute_path_outside_the_workspace_is_refused_and_creates_nothing() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("cron.d").join("x");
        let registry = create_tool_registry(workspace.path())
            .with_action_gate(allow_gate(), subject(EffectClass::Production));
        let err = registry
            .execute(
                "write_file",
                json!({ "path": target.to_str().unwrap(), "content": "* * * * * root id" }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ToolError::PathSecurityViolation { .. } | ToolError::InvalidArguments { .. }
            ),
            "{err:?}"
        );
        assert!(!target.exists());
        assert!(!outside.path().join("cron.d").exists());
    }

    #[tokio::test]
    async fn write_file_through_a_scoped_registry_cannot_leave_the_workspace_either() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("x");
        let identity = identity_with(EffectClass::Workspace, &["write_file"]);
        let registry = create_tool_registry_for(workspace.path(), &identity).unwrap();
        let err = registry
            .execute(
                "write_file",
                json!({ "path": target.to_str().unwrap(), "content": "x" }),
            )
            .await
            .unwrap_err();
        assert!(!matches!(err, ToolError::Io(_)), "{err:?}");
        assert!(!target.exists());
    }

    struct EscalatingAuditor;

    #[async_trait]
    impl crate::action_auditor::ActionAuditor for EscalatingAuditor {
        fn name(&self) -> &str {
            "escalating"
        }

        async fn review_action(
            &self,
            _review: &ActionReview,
            _context: &ActionContext<'_>,
        ) -> Result<ActionVerdict, crate::action_auditor::ActionAuditError> {
            Ok(ActionVerdict::escalate(vec![Reason::new(
                ReasonCode::Other,
                "needs a human",
            )]))
        }
    }

    fn escalating_registry(
        sink: &Arc<crate::test_support::escalation::CapturingSink>,
    ) -> (ToolRegistry, Arc<EscalationLog>) {
        let (escalator, log) = crate::test_support::escalation::escalator(sink);
        let gate = Arc::new(ActionGate::new(
            Arc::new(EscalatingAuditor),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut registry = ToolRegistry::new()
            .with_action_gate(gate, subject(EffectClass::Production))
            .with_action_escalator(escalator);
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        (registry, log)
    }

    #[tokio::test]
    async fn an_escalate_verdict_reaches_the_escalator_with_task_context() {
        let sink = crate::test_support::escalation::CapturingSink::new(false);
        let (registry, log) = escalating_registry(&sink);
        let err = registry.execute("push", json!({})).await.unwrap_err();
        assert!(matches!(
            err,
            ToolError::ActionDenied(ActionDenied::Escalate { .. })
        ));
        let seen = sink.escalations();
        assert_eq!(seen.len(), 1);
        let escalation = &seen[0];
        assert_eq!(escalation.severity, crate::escalation::Severity::Blocked);
        assert_eq!(
            escalation.source,
            crate::escalation::EscalationSource::Auditor
        );
        assert_eq!(escalation.repo, "example/repo");
        assert_eq!(escalation.task_id, Some(TaskId("t1".to_string())));
        assert!(escalation.summary.contains("push"));
        assert!(escalation
            .evidence
            .iter()
            .any(|line| line.contains("needs a human")));
        assert!(!escalation.suggested_action.is_empty());
        assert!(!log.production_held("example/repo"));
        assert_eq!(log.snapshot(chrono::Utc::now()).tracked, 1);
    }

    #[tokio::test]
    async fn a_failing_sink_does_not_turn_an_escalation_into_an_allow() {
        let sink = crate::test_support::escalation::CapturingSink::new(true);
        let (registry, _log) = escalating_registry(&sink);
        let err = registry.execute("push", json!({})).await.unwrap_err();
        assert!(matches!(
            err,
            ToolError::ActionDenied(ActionDenied::Escalate { .. })
        ));
        assert_eq!(sink.escalations().len(), 1);
    }

    #[tokio::test]
    async fn blocks_are_not_escalated_until_the_third() {
        let sink = crate::test_support::escalation::CapturingSink::new(false);
        let (escalator, _log) = crate::test_support::escalation::escalator(&sink);
        let (_auditor, gate) = counting_gate();
        let mut registry = ToolRegistry::new()
            .with_action_gate(gate, subject(EffectClass::Production))
            .with_action_escalator(escalator);
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        for _ in 0..2 {
            registry.execute("push", json!({})).await.unwrap_err();
        }
        assert!(sink.escalations().is_empty());
        registry.execute("push", json!({})).await.unwrap_err();
        assert_eq!(sink.escalations().len(), 1);
    }

    #[tokio::test]
    async fn an_escalation_without_a_subject_uses_the_unscoped_repo_label() {
        let sink = crate::test_support::escalation::CapturingSink::new(false);
        let (escalator, _log) = crate::test_support::escalation::escalator(&sink);
        let mut registry = ToolRegistry::new().with_action_escalator(escalator);
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        for _ in 0..3 {
            registry.execute("push", json!({})).await.unwrap_err();
        }
        let seen = sink.escalations();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].repo, crate::scope::UNSCOPED_IDENTITY);
    }

    struct LeaseNameRecorder {
        names: std::sync::Mutex<Vec<(EffectClass, String)>>,
    }

    #[async_trait]
    impl crate::action_auditor::ActionAuditor for LeaseNameRecorder {
        fn name(&self) -> &str {
            "lease-name-recorder"
        }

        async fn review_action(
            &self,
            review: &ActionReview,
            context: &ActionContext<'_>,
        ) -> Result<ActionVerdict, crate::action_auditor::ActionAuditError> {
            let effect = match review.effect_class {
                EffectClass::Repository => crate::leases::Effect::Repository,
                EffectClass::Sandbox => crate::leases::Effect::Sandbox,
                _ => crate::leases::Effect::Production,
            };
            let names = crate::leases::required_leases(effect, &context.lease).unwrap();
            let joined = names.iter().map(ToString::to_string).collect::<Vec<_>>();
            self.names
                .lock()
                .unwrap()
                .push((review.effect_class, joined.join(",")));
            Ok(ActionVerdict::Allow)
        }
    }

    #[tokio::test]
    async fn only_the_sandbox_lease_normalises_the_repository_while_branch_and_deploy_keep_the_raw_spelling(
    ) {
        let recorder = Arc::new(LeaseNameRecorder {
            names: std::sync::Mutex::new(Vec::new()),
        });
        let gate = Arc::new(ActionGate::new(
            recorder.clone(),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut named = subject(EffectClass::Production);
        named.repo = "O/N".to_string();
        named.branch = Some("feat/x".to_string());
        named.pr = Some(7);
        named.environment = Some("staging".to_string());
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        registry.register(StubTool::boxed("sandbox", EffectClass::Sandbox));
        registry.register(StubTool::boxed("deploy", EffectClass::Production));
        let registry = registry.with_action_gate(gate, named);
        for tool in ["push", "sandbox", "deploy"] {
            registry.execute(tool, json!({})).await.unwrap();
        }
        let seen = recorder.names.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                (EffectClass::Repository, "branch:O/N:feat/x".to_string()),
                (EffectClass::Sandbox, "sandbox:o/n:7".to_string()),
                (EffectClass::Production, "deploy:O/N:staging".to_string()),
            ]
        );
    }

    fn inspecting_registry(inspector: fn(&str, &Value) -> Result<(), String>) -> ToolRegistry {
        let rules = crate::action_auditor::RuleActionAuditor::new(
            Arc::new(crate::windows::WindowSet::default()),
            Arc::new(crate::leases::InMemoryLeaseStore::default()),
            chrono::Duration::minutes(10),
        )
        .with_inspector(inspector);
        let gate = Arc::new(ActionGate::new(
            Arc::new(rules),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut registry =
            ToolRegistry::new().with_action_gate(gate, subject(EffectClass::Workspace));
        registry.register(StubTool::boxed("run_command", EffectClass::Workspace));
        registry.register(StubTool::boxed("write_file", EffectClass::Workspace));
        registry
    }

    fn reject_every_command(_tool: &str, _args: &Value) -> Result<(), String> {
        Err("rejected by the inspector".to_string())
    }

    fn accept_every_command(_tool: &str, _args: &Value) -> Result<(), String> {
        Ok(())
    }

    #[tokio::test]
    async fn run_command_is_refused_when_the_inspector_rejects_it_and_never_runs() {
        let registry = inspecting_registry(reject_every_command);
        let err = registry
            .execute("run_command", json!({ "command": "x" }))
            .await
            .unwrap_err();
        match err {
            ToolError::ActionDenied(ActionDenied::Block { reasons }) => {
                assert!(reasons[0].detail.contains("rejected by the inspector"));
            }
            other => panic!("expected a block, got {other:?}"),
        }
        assert_eq!(registry.action_reviews().len(), 1);
        assert!(registry.execute("write_file", json!({})).await.is_ok());
        assert_eq!(registry.action_reviews().len(), 1);
    }

    #[tokio::test]
    async fn run_command_is_reviewed_and_runs_when_the_inspector_accepts_it() {
        let registry = inspecting_registry(accept_every_command);
        assert!(registry
            .execute("run_command", json!({ "command": "x" }))
            .await
            .is_ok());
        let reviews = registry.action_reviews();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].review.tool, "run_command");
        assert!(reviews[0].verdict.is_allow());
    }

    #[tokio::test]
    async fn run_command_on_a_registry_with_no_gate_is_refused_by_default() {
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("run_command", EffectClass::Workspace));
        let err = registry
            .execute("run_command", json!({"command": "ls"}))
            .await
            .unwrap_err();
        match err {
            ToolError::ActionDenied(ActionDenied::Block { reasons }) => {
                assert!(reasons
                    .iter()
                    .any(|r| r.detail.contains("no action auditor configured")));
            }
            other => panic!("expected a block, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_third_denial_in_a_task_is_upgraded_to_an_escalation() {
        let auditor = Arc::new(CountingAuditor::new());
        let gate = Arc::new(ActionGate::new(
            auditor,
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        let registry = registry.with_action_gate(gate, subject(EffectClass::Production));

        for _ in 0..2 {
            let err = registry.execute("push", json!({})).await.unwrap_err();
            assert!(matches!(
                err,
                ToolError::ActionDenied(ActionDenied::Block { .. })
            ));
        }
        let third = registry.execute("push", json!({})).await.unwrap_err();
        match third {
            ToolError::ActionDenied(ActionDenied::Escalate { reasons }) => {
                assert!(reasons
                    .iter()
                    .any(|r| r.code == crate::auditor::ReasonCode::RepeatedDenials));
            }
            other => panic!("expected ActionDenied::Escalate on the third denial, got {other:?}"),
        }
        let reviews = registry.action_reviews();
        assert_eq!(reviews.len(), 3);
        assert_eq!(
            reviews[2].verdict.kind(),
            crate::auditor::VerdictKind::Escalate,
            "the logged verdict must reflect the escalation, not the auditor's raw block"
        );
    }

    const CONTENT_INSPECTED: [&str; 4] = [
        "run_command",
        "msg_send",
        "session_set_note",
        "sessions_query",
    ];

    fn message_registry(
        auditor: Option<Arc<dyn crate::action_auditor::ActionAuditor>>,
    ) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        for name in ["msg_send", "session_set_note", "sessions_query"] {
            registry.register(StubTool::boxed(name, EffectClass::None));
        }
        match auditor {
            Some(a) => registry.with_action_gate(
                Arc::new(ActionGate::new(
                    a,
                    crate::action_auditor::ActionAuditLog::in_memory(),
                )),
                subject(EffectClass::Production),
            ),
            None => registry,
        }
    }

    #[test]
    fn the_content_inspected_list_is_pinned() {
        let registry = ToolRegistry::new();
        let inspected: Vec<&str> = [
            "run_command",
            "msg_send",
            "msg_recv",
            "session_set_note",
            "sessions_query",
            "sessions_list",
            "session_describe",
            "sessions_tree",
            "write_file",
            "read_file",
            "",
        ]
        .into_iter()
        .filter(|n| registry.inspects_content(n))
        .collect();
        assert_eq!(inspected, CONTENT_INSPECTED);
        assert_eq!(
            crate::action_auditor::MESSAGE_TOOLS,
            ["msg_send", "session_set_note", "sessions_query"]
        );
    }

    #[tokio::test]
    async fn message_tools_with_no_gate_attached_are_refused() {
        for name in crate::action_auditor::MESSAGE_TOOLS {
            let registry = message_registry(None);
            let err = registry.execute(name, json!({})).await.unwrap_err();
            match err {
                ToolError::ActionDenied(ActionDenied::Block { reasons }) => assert!(
                    reasons
                        .iter()
                        .any(|r| r.detail.contains("no action auditor configured")),
                    "{name}"
                ),
                other => panic!("{name}: expected a block, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn message_tools_run_under_an_allow_auditor_and_are_reviewed_at_none() {
        let registry = message_registry(Some(Arc::new(AllowAuditor)));
        for name in crate::action_auditor::MESSAGE_TOOLS {
            let out = registry.execute(name, json!({})).await.unwrap();
            assert_eq!(out["class"], "none", "{name}");
        }
        let reviews = registry.action_reviews();
        assert_eq!(reviews.len(), 3);
        assert!(reviews
            .iter()
            .all(|r| r.review.effect_class == EffectClass::None));
    }

    #[tokio::test]
    async fn message_tools_are_denied_under_block_and_escalate_auditors() {
        for name in crate::action_auditor::MESSAGE_TOOLS {
            let blocked = message_registry(Some(Arc::new(CountingAuditor::new())));
            let escalated = message_registry(Some(Arc::new(EscalatingAuditor)));
            assert!(matches!(
                blocked.execute(name, json!({})).await.unwrap_err(),
                ToolError::ActionDenied(ActionDenied::Block { .. })
            ));
            assert!(matches!(
                escalated.execute(name, json!({})).await.unwrap_err(),
                ToolError::ActionDenied(ActionDenied::Escalate { .. })
            ));
        }
    }

    #[tokio::test]
    async fn the_third_message_tool_denial_escalates_with_repeated_denials() {
        let registry = message_registry(Some(Arc::new(CountingAuditor::new())));
        for _ in 0..2 {
            assert!(matches!(
                registry.execute("msg_send", json!({})).await.unwrap_err(),
                ToolError::ActionDenied(ActionDenied::Block { .. })
            ));
        }
        match registry.execute("msg_send", json!({})).await.unwrap_err() {
            ToolError::ActionDenied(ActionDenied::Escalate { reasons }) => assert!(reasons
                .iter()
                .any(|r| r.code == crate::auditor::ReasonCode::RepeatedDenials)),
            other => panic!("expected escalation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_scope_denied_message_tool_never_reaches_the_auditor() {
        let auditor = Arc::new(CountingAuditor::new());
        let registry = ToolRegistry::new().with_action_gate(
            Arc::new(ActionGate::new(
                auditor.clone(),
                crate::action_auditor::ActionAuditLog::in_memory(),
            )),
            subject(EffectClass::Production),
        );
        assert!(registry.execute("msg_send", json!({})).await.is_err());
        assert_eq!(auditor.calls(), 0);
    }

    #[tokio::test]
    async fn a_planted_token_in_a_blocked_msg_send_reaches_no_audit_telemetry_or_escalation_output()
    {
        const PLANTED: &str = "ghp_FAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKE0123";
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("action_audit.jsonl");
        let telemetry_path = dir.path().join("telemetry.jsonl");
        let exporter = crate::telemetry::JsonlExporter::new(&telemetry_path, 1 << 20);
        let telemetry =
            Arc::new(crate::telemetry::TelemetrySystem::new().add_exporter(Box::new(exporter)));
        let sink = crate::test_support::escalation::CapturingSink::new(false);
        let (escalator, escalations) = crate::test_support::escalation::escalator(&sink);
        let gate = Arc::new(ActionGate::new(
            Arc::new(EscalatingAuditor),
            crate::action_auditor::ActionAuditLog::file(&audit_path),
        ));
        assert!(
            gate.set_sink(Arc::new(crate::action_auditor::TelemetrySink::new(
                Arc::clone(&telemetry)
            )))
        );
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("msg_send", EffectClass::None));
        let registry = registry
            .with_action_gate(gate, subject(EffectClass::Production))
            .with_action_escalator(escalator);

        let err = registry
            .execute(
                "msg_send",
                json!({"to": "peer", "body": format!("token {PLANTED}")}),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ToolError::ActionDenied(ActionDenied::Escalate { .. })
        ));
        telemetry.export_all().await.unwrap();

        let audit = std::fs::read_to_string(&audit_path).unwrap();
        let telemetry_out = std::fs::read_to_string(&telemetry_path).unwrap();
        let evidence = serde_json::to_string(&sink.escalations()).unwrap();
        let returned = format!("{err:?}{}", err);
        let in_memory = serde_json::to_string(&registry.action_reviews()).unwrap();
        assert!(!audit.is_empty() && !telemetry_out.is_empty() && !evidence.is_empty());
        let _ = escalations;
        for (name, text) in [
            ("audit file", &audit),
            ("telemetry", &telemetry_out),
            ("escalation evidence", &evidence),
            ("error returned to the agent", &returned),
            ("in-memory reviews", &in_memory),
        ] {
            assert!(!text.contains(PLANTED), "{name} leaked the token");
            assert!(!text.contains("token ghp"), "{name} leaked the body");
        }
    }

    #[tokio::test]
    async fn a_planted_token_used_as_an_argument_key_reaches_no_audit_telemetry_or_escalation_output(
    ) {
        const KEY: &str = "AKIAFAKEFAKEFAKE0123";
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("action_audit.jsonl");
        let telemetry_path = dir.path().join("telemetry.jsonl");
        let exporter = crate::telemetry::JsonlExporter::new(&telemetry_path, 1 << 20);
        let telemetry =
            Arc::new(crate::telemetry::TelemetrySystem::new().add_exporter(Box::new(exporter)));
        let sink = crate::test_support::escalation::CapturingSink::new(false);
        let (escalator, _log) = crate::test_support::escalation::escalator(&sink);
        let gate = Arc::new(ActionGate::new(
            Arc::new(EscalatingAuditor),
            crate::action_auditor::ActionAuditLog::file(&audit_path),
        ));
        assert!(
            gate.set_sink(Arc::new(crate::action_auditor::TelemetrySink::new(
                Arc::clone(&telemetry)
            )))
        );
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("msg_send", EffectClass::None));
        let registry = registry
            .with_action_gate(gate, subject(EffectClass::Production))
            .with_action_escalator(escalator);
        let err = registry
            .execute("msg_send", json!({ KEY: "v", "body": "hello" }))
            .await
            .unwrap_err();
        telemetry.export_all().await.unwrap();
        let outputs = [
            ("audit file", std::fs::read_to_string(&audit_path).unwrap()),
            (
                "telemetry",
                std::fs::read_to_string(&telemetry_path).unwrap(),
            ),
            (
                "escalation evidence",
                serde_json::to_string(&sink.escalations()).unwrap(),
            ),
            ("error returned", format!("{err:?}{err}")),
            (
                "in-memory reviews",
                serde_json::to_string(&registry.action_reviews()).unwrap(),
            ),
        ];
        for (name, text) in outputs {
            assert!(!text.is_empty(), "{name}");
            assert!(!text.contains(KEY), "{name} leaked the key name");
        }
    }

    #[tokio::test]
    async fn an_auditor_escalating_directly_is_returned_and_logged_as_an_escalation() {
        struct AlwaysEscalates;

        #[async_trait]
        impl crate::action_auditor::ActionAuditor for AlwaysEscalates {
            fn name(&self) -> &str {
                "always-escalates"
            }

            async fn review_action(
                &self,
                _review: &ActionReview,
                _context: &ActionContext<'_>,
            ) -> Result<ActionVerdict, crate::action_auditor::ActionAuditError> {
                Ok(ActionVerdict::escalate(vec![Reason::new(
                    ReasonCode::Other,
                    "escalated directly by the auditor",
                )]))
            }
        }

        let gate = Arc::new(ActionGate::new(
            Arc::new(AlwaysEscalates),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("sandbox_deploy", EffectClass::Sandbox));
        let registry = registry.with_action_gate(gate, subject(EffectClass::Production));

        let err = registry
            .execute("sandbox_deploy", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ToolError::ActionDenied(ActionDenied::Escalate { .. })
        ));
        let reviews = registry.action_reviews();
        assert_eq!(reviews.len(), 1);
        assert_eq!(
            reviews[0].verdict.kind(),
            crate::auditor::VerdictKind::Escalate
        );
    }

    #[tokio::test]
    async fn allowed_calls_accumulate_as_prior_actions_for_the_next_review() {
        struct RecordingAuditor {
            seen_prior: Mutex<Vec<Vec<EffectClass>>>,
        }

        #[async_trait]
        impl crate::action_auditor::ActionAuditor for RecordingAuditor {
            fn name(&self) -> &str {
                "recording"
            }

            async fn review_action(
                &self,
                review: &ActionReview,
                _context: &ActionContext<'_>,
            ) -> Result<ActionVerdict, crate::action_auditor::ActionAuditError> {
                self.seen_prior
                    .lock()
                    .unwrap()
                    .push(review.prior_actions.clone());
                Ok(ActionVerdict::Allow)
            }
        }

        let auditor = Arc::new(RecordingAuditor {
            seen_prior: Mutex::new(Vec::new()),
        });
        let gate = Arc::new(ActionGate::new(
            auditor.clone(),
            crate::action_auditor::ActionAuditLog::in_memory(),
        ));
        let mut registry = ToolRegistry::new();
        registry.register(StubTool::boxed("push", EffectClass::Repository));
        registry.register(StubTool::boxed("ci_trigger", EffectClass::Ci));
        let registry = registry.with_action_gate(gate, subject(EffectClass::Production));

        registry.execute("push", json!({})).await.unwrap();
        registry.execute("ci_trigger", json!({})).await.unwrap();

        let seen = auditor.seen_prior.lock().unwrap();
        assert_eq!(seen[0], Vec::<EffectClass>::new());
        assert_eq!(seen[1], vec![EffectClass::Repository]);
    }

    mod write_overwrite_guard {
        use super::*;

        fn tool_in(dir: &std::path::Path) -> WriteFileTool {
            let protected = crate::protected::ProtectedPaths::with_config_dir(dir, None);
            WriteFileTool::guarded(dir.to_path_buf(), None, protected)
        }

        fn numbered(count: usize) -> String {
            (0..count).map(|n| format!("line {n}\n")).collect()
        }

        fn refusal(err: ToolError) -> String {
            match err {
                ToolError::InvalidArguments { message } => message,
                other => panic!("expected InvalidArguments, got {other:?}"),
            }
        }

        async fn attempt(old: &str, args: Value) -> (ToolResult<Value>, String) {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("f.rs"), old).unwrap();
            let result = tool_in(dir.path()).execute(args).await;
            let on_disk = std::fs::read_to_string(dir.path().join("f.rs")).unwrap();
            (result, on_disk)
        }

        #[tokio::test]
        async fn an_existing_file_is_not_replaced_without_overwrite() {
            for args in [
                json!({ "path": "f.rs", "content": "new" }),
                json!({ "path": "f.rs", "content": "new", "overwrite": false }),
            ] {
                let (result, on_disk) = attempt("old\n", args).await;
                let message = refusal(result.unwrap_err());
                assert_eq!(on_disk, "old\n");
                for needle in [
                    "f.rs already exists",
                    "Nothing was written",
                    "edit_file",
                    "`line`",
                    "overwrite=true",
                    "replaces the whole file",
                ] {
                    assert!(message.contains(needle), "{needle}: {message}");
                }
            }
        }

        #[tokio::test]
        async fn an_empty_existing_file_also_needs_overwrite() {
            let (result, on_disk) = attempt("", json!({ "path": "f.rs", "content": "new" })).await;
            refusal(result.unwrap_err());
            assert_eq!(on_disk, "");
        }

        #[tokio::test]
        async fn overwrite_true_replaces_the_whole_file() {
            let (result, on_disk) = attempt(
                "a long old line\nand another\n",
                json!({ "path": "f.rs", "content": "new", "overwrite": true }),
            )
            .await;
            let value = result.unwrap();
            assert_eq!(value["success"], true);
            assert_eq!(value["bytes_written"], 3);
            assert_eq!(on_disk, "new");
        }

        #[tokio::test]
        async fn a_new_file_needs_no_overwrite_and_accepts_it() {
            let dir = tempfile::tempdir().unwrap();
            let tool = tool_in(dir.path());
            tool.execute(json!({ "path": "a/new.rs", "content": "x" }))
                .await
                .unwrap();
            tool.execute(json!({ "path": "b.rs", "content": "y", "overwrite": true }))
                .await
                .unwrap();
            tool.execute(json!({ "path": "c.rs", "content": "z", "overwrite": false }))
                .await
                .unwrap();
            for (name, content) in [("a/new.rs", "x"), ("b.rs", "y"), ("c.rs", "z")] {
                assert_eq!(
                    std::fs::read_to_string(dir.path().join(name)).unwrap(),
                    content
                );
            }
        }

        #[tokio::test]
        async fn overwrite_of_any_other_type_is_rejected_before_anything_is_written() {
            for wrong in [
                json!("true"),
                json!("false"),
                json!(1),
                json!(0),
                json!(null),
                json!([true]),
                json!({}),
            ] {
                let (result, on_disk) = attempt(
                    "old\n",
                    json!({ "path": "f.rs", "content": "new", "overwrite": wrong }),
                )
                .await;
                let message = refusal(result.unwrap_err());
                assert!(
                    message.contains("'overwrite' must be a JSON boolean"),
                    "{message}"
                );
                assert_eq!(on_disk, "old\n");

                let dir = tempfile::tempdir().unwrap();
                tool_in(dir.path())
                    .execute(json!({ "path": "new.rs", "content": "x", "overwrite": wrong }))
                    .await
                    .unwrap_err();
                assert!(!dir.path().join("new.rs").exists());
            }
        }

        #[tokio::test]
        async fn a_window_of_a_long_file_cannot_replace_it_even_with_overwrite() {
            let old = numbered(980);
            let (result, on_disk) = attempt(
                &old,
                json!({ "path": "f.rs", "content": numbered(228), "overwrite": true }),
            )
            .await;
            let message = refusal(result.unwrap_err());
            assert_eq!(on_disk, old);
            for needle in ["980 lines", "228 lines", "Nothing was written", "edit_file"] {
                assert!(message.contains(needle), "{needle}: {message}");
            }
        }

        #[tokio::test]
        async fn the_shrink_limit_starts_above_twenty_lines_and_below_half() {
            for (old, new, allowed) in [
                (20, 0, true),
                (20, 1, true),
                (21, 10, false),
                (21, 11, true),
                (40, 19, false),
                (40, 20, true),
                (21, 0, false),
                (21, 400, true),
            ] {
                let (result, on_disk) = attempt(
                    &numbered(old),
                    json!({ "path": "f.rs", "content": numbered(new), "overwrite": true }),
                )
                .await;
                assert_eq!(result.is_ok(), allowed, "{old} -> {new}");
                let expected = if allowed { new } else { old };
                assert_eq!(on_disk, numbered(expected), "{old} -> {new}");
            }
        }

        #[tokio::test]
        async fn a_last_line_without_a_newline_is_counted() {
            let old = numbered(20) + "tail";
            let (result, on_disk) = attempt(
                &old,
                json!({ "path": "f.rs", "content": "a\nb", "overwrite": true }),
            )
            .await;
            let message = refusal(result.unwrap_err());
            assert!(message.contains("21 lines"), "{message}");
            assert!(message.contains("2 lines"), "{message}");
            assert_eq!(on_disk, old);
        }

        #[tokio::test]
        async fn a_long_file_that_is_not_utf8_is_still_guarded() {
            let dir = tempfile::tempdir().unwrap();
            let old = [0xff, b'\n'].repeat(30);
            std::fs::write(dir.path().join("blob"), &old).unwrap();
            tool_in(dir.path())
                .execute(json!({ "path": "blob", "content": "x", "overwrite": true }))
                .await
                .unwrap_err();
            assert_eq!(std::fs::read(dir.path().join("blob")).unwrap(), old);
        }

        #[tokio::test]
        async fn out_of_scope_files_are_denied_alike_whether_or_not_they_exist() {
            let ws = scoped_workspace();
            let tool =
                WriteFileTool::scoped(ws.path().to_path_buf(), path_scope(&["api/**"], None));
            for overwrite in [false, true] {
                for path in ["docs/README.md", "docs/absent.md"] {
                    let err = tool
                        .execute(json!({ "path": path, "content": "x", "overwrite": overwrite }))
                        .await
                        .unwrap_err();
                    assert_eq!(denial(err).tool, "write_file");
                }
            }
            assert_eq!(
                std::fs::read_to_string(ws.path().join("docs/README.md")).unwrap(),
                "shared docs"
            );
        }

        #[tokio::test]
        async fn protected_and_hardlinked_files_are_refused_before_the_overwrite_guard() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("flake.nix"), numbered(100)).unwrap();
            std::fs::write(dir.path().join("a.txt"), numbered(100)).unwrap();
            std::fs::hard_link(dir.path().join("a.txt"), dir.path().join("b.txt")).unwrap();
            for path in ["flake.nix", "b.txt"] {
                let err = tool_in(dir.path())
                    .execute(json!({ "path": path, "content": "x" }))
                    .await
                    .unwrap_err();
                assert!(
                    matches!(&err, ToolError::ProtectedPath(_)),
                    "{path}: {err:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_refused_overwrite_is_not_recorded_as_a_denial() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("f.rs"), "old").unwrap();
            let registry = create_tool_registry(dir.path());
            registry
                .execute("write_file", json!({ "path": "f.rs", "content": "new" }))
                .await
                .unwrap_err();
            assert!(registry.denials().is_empty());
        }

        #[test]
        fn the_schema_offers_an_optional_boolean_overwrite() {
            let definition = tool_in(std::path::Path::new(".")).definition().function;
            let properties = definition.parameters.properties.unwrap();
            assert!(matches!(
                properties["overwrite"].schema_type,
                SchemaType::Boolean
            ));
            assert_eq!(
                definition.parameters.required.unwrap(),
                vec!["path".to_string(), "content".to_string()]
            );
            for needle in ["edit_file", "overwrite=true", "replaces the whole file"] {
                assert!(
                    definition.description.contains(needle),
                    "{needle}: {}",
                    definition.description
                );
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]
            #[test]
            fn overwrite_is_refused_exactly_when_a_long_file_loses_over_half(
                old in 0usize..60,
                new in 0usize..60,
            ) {
                let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
                let (result, on_disk) = runtime.block_on(attempt(
                    &numbered(old),
                    json!({ "path": "f.rs", "content": numbered(new), "overwrite": true }),
                ));
                let refused = old > 20 && new * 2 < old;
                prop_assert_eq!(result.is_err(), refused);
                prop_assert_eq!(on_disk, numbered(if refused { old } else { new }));
            }
        }
    }

    mod exec_capability_gating {
        use super::*;
        use crate::exec_capabilities::tests::{fixture, identity_with, ready_environment};

        fn registry_for(
            tools: &str,
            env: &crate::exec_capabilities::Environment,
            root: &std::path::Path,
        ) -> ToolRegistry {
            let identity = identity_with(tools);
            let mut registry =
                create_tool_registry_with_scope(root, None, None, ProtectedPaths::for_repo(root));
            registry.register_exec_capabilities(root, &identity, env);
            registry.scoped_for(&identity)
        }

        #[test]
        fn a_card_naming_the_cargo_tools_receives_them() {
            let f = fixture();
            let env = ready_environment(f.bin.path(), f.home.path());
            let registry = registry_for(
                "\"read_file\", \"cargo_check\", \"cargo_test\", \"cargo_build\"",
                &env,
                f.repo.path(),
            );
            for name in ["cargo_check", "cargo_test", "cargo_build"] {
                let tool = registry.get_tool(name).unwrap_or_else(|| panic!("{name}"));
                assert_eq!(tool.effect_class(), EffectClass::Workspace);
            }
            assert!(registry.tools_unavailable().is_empty());
        }

        #[test]
        fn read_only_cards_receive_no_exec_tool_even_when_everything_is_in_place() {
            let f = fixture();
            let env = ready_environment(f.bin.path(), f.home.path());
            for tools in [
                "\"read_file\", \"search\", \"list_directory\", \"git_diff\", \"git_status\"",
                "\"*\"",
                "\"cargo_*\"",
                "\"read_file\"",
            ] {
                let registry = registry_for(tools, &env, f.repo.path());
                for name in ["cargo_check", "cargo_test", "cargo_build", "run_command"] {
                    assert!(registry.get_tool(name).is_none(), "{tools}: {name}");
                }
                assert!(registry.tools_unavailable().is_empty(), "{tools}");
            }
        }

        #[test]
        fn a_missing_prerequisite_leaves_the_tools_absent_and_says_why() {
            let f = fixture();
            let mut env = ready_environment(f.bin.path(), f.home.path());
            env.offline = false;
            let registry = registry_for("\"cargo_check\", \"read_file\"", &env, f.repo.path());
            assert!(registry.get_tool("cargo_check").is_none());
            assert!(registry.get_tool("read_file").is_some());
            let unavailable = registry.tools_unavailable();
            assert_eq!(unavailable.len(), 1);
            assert_eq!(unavailable[0].tools, vec!["cargo_check"]);
            assert!(unavailable[0].reason.contains("CARGO_NET_OFFLINE"));
        }

        #[test]
        fn registering_a_tool_by_other_means_clears_its_unavailable_entry() {
            let f = fixture();
            let mut env = ready_environment(f.bin.path(), f.home.path());
            env.is_root = false;
            let identity = identity_with("\"cargo_check\"");
            let mut registry = ToolRegistry::new();
            registry.register_exec_capabilities(f.repo.path(), &identity, &env);
            assert_eq!(registry.tools_unavailable().len(), 1);
            registry.register(StubTool::boxed("cargo_check", EffectClass::Workspace));
            assert!(registry.tools_unavailable().is_empty());
        }

        #[test]
        fn sandboxed_argv_is_offline_and_rejects_option_like_arguments() {
            let argv = CargoVerb::Check
                .argv(&serde_json::json!({"package": "marigold-core"}))
                .unwrap();
            assert_eq!(
                argv,
                ["cargo", "check", "--offline", "--package", "marigold-core"]
            );
            let argv = CargoVerb::Test
                .argv(&serde_json::json!({"test_filter": "parses"}))
                .unwrap();
            assert_eq!(argv, ["cargo", "test", "--offline", "parses"]);
            let argv = CargoVerb::Build
                .argv(&serde_json::json!({"release": "true"}))
                .unwrap();
            assert_eq!(argv, ["cargo", "build", "--offline", "--release"]);
            for verb in [CargoVerb::Check, CargoVerb::Test, CargoVerb::Build] {
                assert!(verb
                    .argv(&serde_json::json!({"package": "--manifest-path=/x"}))
                    .is_err());
            }
            assert!(CargoVerb::Test
                .argv(&serde_json::json!({"test_filter": "--nocapture"}))
                .is_err());
            assert!(CargoVerb::from_tool("cargo_bench").is_none());
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use std::collections::HashMap;

    /// Model ToolRegistry::register as a pure HashMap insert.
    ///
    /// The real `register()` calls `HashMap::insert(name, tool)` which
    /// silently overwrites any previous entry with the same key. This
    /// harness verifies that property: after two inserts with the same
    /// key, only the last value survives and the collection size is 1.
    #[kani::proof]
    fn register_overwrites_duplicate_key() {
        let mut map: HashMap<u8, u8> = HashMap::new();

        let key: u8 = kani::any();
        let val1: u8 = kani::any();
        let val2: u8 = kani::any();

        map.insert(key, val1);
        assert_eq!(map.len(), 1);

        // Second insert with the same key silently overwrites
        let old = map.insert(key, val2);
        assert_eq!(old, Some(val1));
        assert_eq!(map.len(), 1);
        assert_eq!(map[&key], val2);
    }

    /// When different keys are used, both entries are preserved.
    #[kani::proof]
    fn register_distinct_keys_preserved() {
        let mut map: HashMap<u8, u8> = HashMap::new();

        let k1: u8 = kani::any();
        let k2: u8 = kani::any();
        kani::assume(k1 != k2);

        let v1: u8 = kani::any();
        let v2: u8 = kani::any();

        map.insert(k1, v1);
        map.insert(k2, v2);

        assert_eq!(map.len(), 2);
        assert_eq!(map[&k1], v1);
        assert_eq!(map[&k2], v2);
    }

    /// After removing a key and re-registering, the new value is present.
    #[kani::proof]
    fn register_after_remove_succeeds() {
        let mut map: HashMap<u8, u8> = HashMap::new();

        let key: u8 = kani::any();
        let v1: u8 = kani::any();
        let v2: u8 = kani::any();

        map.insert(key, v1);
        map.remove(&key);
        assert!(map.is_empty());

        map.insert(key, v2);
        assert_eq!(map.len(), 1);
        assert_eq!(map[&key], v2);
    }
}
