use super::rule::ToolFilter;
use super::{
    reason, Hook, HookDecision, HookEvent, HookRecord, HooksError, RuleAction, ToolOutcome,
};
use crate::action_auditor::ActionReview;
use crate::container::{exec_in_container, ContainerHandle};
use crate::effects::EffectClass;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_ARGS_ENV_BYTES: usize = 16 * 1024;
const MAX_DETAIL_CHARS: usize = 300;
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MAX_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandResult {
    pub success: bool,
    pub output: String,
}

/// Runs a hook's command somewhere that is not the host. The only
/// production implementation is [`ContainerCommandRunner`], which execs in
/// the task's dev container.
#[async_trait]
pub trait HookCommandRunner: Send + Sync {
    async fn run(&self, argv: &[String], env: &[(String, String)])
        -> Result<CommandResult, String>;
}

pub struct ContainerCommandRunner {
    handle: Arc<ContainerHandle>,
    working_dir: Option<String>,
}

impl ContainerCommandRunner {
    pub fn new(handle: Arc<ContainerHandle>, working_dir: Option<String>) -> Self {
        Self {
            handle,
            working_dir,
        }
    }
}

pub(super) fn env_wrapped(argv: &[String], env: &[(String, String)]) -> Vec<String> {
    let mut full = vec!["env".to_string(), "--".to_string()];
    full.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
    full.extend(argv.iter().cloned());
    full
}

#[async_trait]
impl HookCommandRunner for ContainerCommandRunner {
    async fn run(
        &self,
        argv: &[String],
        env: &[(String, String)],
    ) -> Result<CommandResult, String> {
        let full = env_wrapped(argv, env);
        let handle = Arc::clone(&self.handle);
        let working_dir = self.working_dir.clone();
        tokio::task::spawn_blocking(move || {
            let refs: Vec<&str> = full.iter().map(String::as_str).collect();
            exec_in_container(&handle, &refs, working_dir.as_deref())
        })
        .await
        .map_err(|e| e.to_string())?
        .map(|out| CommandResult {
            success: out.success,
            output: if out.stderr.trim().is_empty() {
                out.stdout
            } else {
                out.stderr
            },
        })
        .map_err(|e| e.to_string())
    }
}

fn sanitize(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = flat.trim();
    match trimmed.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((cut, _)) => format!("{}…", &trimmed[..cut]),
        None => trimmed.to_string(),
    }
}

fn truncate_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

/// A hook that runs an argv in the task's container. The event reaches it as
/// `NANNA_HOOK_*` environment variables, never through a shell. Exit status
/// zero means continue; anything else, a timeout or a runner failure refuses
/// a pre-event with `on_failure`. Its output is untrusted text.
pub struct CommandHook {
    name: String,
    events: [HookEvent; 1],
    argv: Vec<String>,
    timeout: Duration,
    on_failure: RuleAction,
    filter: ToolFilter,
    runner: Arc<dyn HookCommandRunner>,
    records: Mutex<Vec<HookRecord>>,
}

pub struct CommandSpec<'a> {
    pub name: &'a str,
    pub event: HookEvent,
    pub argv: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub on_failure: RuleAction,
    pub tools: &'a [String],
    pub min_effect: Option<EffectClass>,
}

impl CommandHook {
    pub fn new(
        spec: CommandSpec<'_>,
        runner: Arc<dyn HookCommandRunner>,
    ) -> Result<Self, HooksError> {
        let CommandSpec {
            name,
            event,
            argv,
            timeout_secs,
            on_failure,
            tools,
            min_effect,
        } = spec;
        let bad = |why: &str| Err(HooksError::invalid(name, why));
        if event == HookEvent::PreSpawn {
            return bad("command hooks run in a task container and cannot serve pre_spawn");
        }
        if argv.is_empty() || argv[0].is_empty() {
            return bad("`command` must name a program");
        }
        if argv[0].contains('=') {
            return bad("the program name must not contain `=`");
        }
        if on_failure == RuleAction::Record {
            return bad("`on_failure` must be `block` or `escalate`");
        }
        let secs = timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
        if secs == 0 || secs > MAX_TIMEOUT_SECS {
            return bad(&format!(
                "`timeout_secs` must be between 1 and {MAX_TIMEOUT_SECS}"
            ));
        }
        Ok(Self {
            name: name.to_string(),
            events: [event],
            argv,
            timeout: Duration::from_secs(secs),
            on_failure,
            filter: ToolFilter::new(name, tools, min_effect)?,
            runner,
            records: Mutex::new(Vec::new()),
        })
    }

    fn environment(
        &self,
        event: HookEvent,
        review: &ActionReview,
        outcome: Option<&ToolOutcome>,
    ) -> Vec<(String, String)> {
        let args = review.args.to_string();
        let mut env = vec![
            ("NANNA_HOOK_EVENT".to_string(), event.to_string()),
            ("NANNA_HOOK_SUBAGENT".to_string(), review.identity.clone()),
            ("NANNA_HOOK_TOOL".to_string(), review.tool.clone()),
            (
                "NANNA_HOOK_EFFECT".to_string(),
                serde_json::to_value(review.effect_class)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
            ),
            (
                "NANNA_HOOK_ARGS".to_string(),
                truncate_utf8(&args, MAX_ARGS_ENV_BYTES).to_string(),
            ),
        ];
        if let Some(outcome) = outcome {
            env.push((
                "NANNA_HOOK_OUTCOME".to_string(),
                if outcome.success {
                    "success"
                } else {
                    "failure"
                }
                .to_string(),
            ));
        }
        env
    }

    async fn execute(
        &self,
        event: HookEvent,
        review: &ActionReview,
        outcome: Option<&ToolOutcome>,
    ) -> Result<(), String> {
        let env = self.environment(event, review, outcome);
        match tokio::time::timeout(self.timeout, self.runner.run(&self.argv, &env)).await {
            Err(_) => Err(format!("timed out after {}s", self.timeout.as_secs())),
            Ok(Err(error)) => Err(format!("could not run: {}", sanitize(&error))),
            Ok(Ok(result)) if result.success => Ok(()),
            Ok(Ok(result)) => Err(format!("failed: {}", sanitize(&result.output))),
        }
    }
}

#[async_trait]
impl Hook for CommandHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn events(&self) -> &[HookEvent] {
        &self.events
    }

    async fn pre_tool(&self, review: &ActionReview) -> HookDecision {
        if !self.filter.matches(review) {
            return HookDecision::Continue;
        }
        match self.execute(HookEvent::PreTool, review, None).await {
            Ok(()) => HookDecision::Continue,
            Err(why) => {
                let reasons = vec![reason(&self.name, why)];
                match self.on_failure {
                    RuleAction::Escalate => HookDecision::Escalate { reasons },
                    _ => HookDecision::Block { reasons },
                }
            }
        }
    }

    async fn post_tool(&self, review: &ActionReview, outcome: &ToolOutcome) {
        if !self.filter.matches(review) {
            return;
        }
        if let Err(why) = self
            .execute(HookEvent::PostTool, review, Some(outcome))
            .await
        {
            self.records
                .lock()
                .expect("hook records poisoned")
                .push(HookRecord {
                    hook: self.name.clone(),
                    event: HookEvent::PostTool,
                    subagent: review.identity.clone(),
                    detail: why,
                });
        }
    }

    fn records(&self) -> Vec<HookRecord> {
        self.records.lock().expect("hook records poisoned").clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::task::TaskId;
    use serde_json::json;

    pub(crate) type SeenCall = (Vec<String>, Vec<(String, String)>);

    pub(crate) struct Scripted {
        pub(crate) result: Mutex<Result<CommandResult, String>>,
        pub(crate) seen: Mutex<Vec<SeenCall>>,
        pub(crate) delay: Option<Duration>,
    }

    impl Scripted {
        pub(crate) fn ok() -> Arc<Self> {
            Self::with(Ok(CommandResult {
                success: true,
                output: String::new(),
            }))
        }

        pub(crate) fn with(result: Result<CommandResult, String>) -> Arc<Self> {
            Arc::new(Self {
                result: Mutex::new(result),
                seen: Mutex::new(Vec::new()),
                delay: None,
            })
        }
    }

    #[async_trait]
    impl HookCommandRunner for Scripted {
        async fn run(
            &self,
            argv: &[String],
            env: &[(String, String)],
        ) -> Result<CommandResult, String> {
            self.seen
                .lock()
                .unwrap()
                .push((argv.to_vec(), env.to_vec()));
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            self.result.lock().unwrap().clone()
        }
    }

    fn review(tool: &str) -> ActionReview {
        ActionReview {
            identity: "rust-implementer".into(),
            task_id: TaskId("t".into()),
            tool: tool.into(),
            args: json!({"command": "ls; rm -rf /"}),
            effect_class: EffectClass::Workspace,
            prior_actions: vec![],
        }
    }

    fn hook(event: HookEvent, runner: Arc<dyn HookCommandRunner>) -> CommandHook {
        CommandHook::new(
            CommandSpec {
                name: "fmt",
                event,
                argv: vec!["cargo".into(), "fmt".into(), "--check".into()],
                timeout_secs: Some(5),
                on_failure: RuleAction::Block,
                tools: &["run_command".to_string()],
                min_effect: None,
            },
            runner,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn success_continues_and_passes_the_event_in_the_environment() {
        let runner = Scripted::ok();
        let hook = hook(HookEvent::PreTool, runner.clone());
        assert!(hook.pre_tool(&review("run_command")).await.is_continue());
        let seen = runner.seen.lock().unwrap();
        assert_eq!(seen[0].0, vec!["cargo", "fmt", "--check"]);
        let env: std::collections::HashMap<_, _> = seen[0].1.iter().cloned().collect();
        assert_eq!(env["NANNA_HOOK_EVENT"], "pre_tool");
        assert_eq!(env["NANNA_HOOK_SUBAGENT"], "rust-implementer");
        assert_eq!(env["NANNA_HOOK_TOOL"], "run_command");
        assert_eq!(env["NANNA_HOOK_EFFECT"], "workspace");
        assert!(env["NANNA_HOOK_ARGS"].contains("rm -rf"));
        assert!(!env.contains_key("NANNA_HOOK_OUTCOME"));
    }

    #[tokio::test]
    async fn a_tool_outside_the_filter_never_runs_the_command() {
        let runner = Scripted::ok();
        let hook = hook(HookEvent::PreTool, runner.clone());
        assert!(hook.pre_tool(&review("read_file")).await.is_continue());
        assert!(runner.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failure_blocks_with_sanitized_untrusted_output() {
        let runner = Scripted::with(Ok(CommandResult {
            success: false,
            output: format!("line\n\u{1b}[31mbad{}", "x".repeat(1000)),
        }));
        let hook = hook(HookEvent::PreTool, runner);
        match hook.pre_tool(&review("run_command")).await {
            HookDecision::Block { reasons } => {
                let text = reasons[0].to_string();
                assert!(text.contains("failed: line"));
                assert!(!text.contains('\n') && !text.contains('\u{1b}'));
                assert!(text.chars().count() < 450, "{}", text.len());
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn on_failure_escalate_escalates() {
        let runner = Scripted::with(Ok(CommandResult {
            success: false,
            output: "no".into(),
        }));
        let hook = CommandHook::new(
            CommandSpec {
                name: "h",
                event: HookEvent::PreTool,
                argv: vec!["x".into()],
                timeout_secs: None,
                on_failure: RuleAction::Escalate,
                tools: &[],
                min_effect: None,
            },
            runner,
        )
        .unwrap();
        assert!(matches!(
            hook.pre_tool(&review("t")).await,
            HookDecision::Escalate { .. }
        ));
    }

    #[tokio::test]
    async fn a_runner_error_fails_closed() {
        let hook = hook(HookEvent::PreTool, Scripted::with(Err("no runtime".into())));
        match hook.pre_tool(&review("run_command")).await {
            HookDecision::Block { reasons } => {
                assert!(reasons[0].to_string().contains("could not run: no runtime"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_timeout_fails_closed() {
        let runner = Arc::new(Scripted {
            result: Mutex::new(Ok(CommandResult {
                success: true,
                output: String::new(),
            })),
            seen: Mutex::new(Vec::new()),
            delay: Some(Duration::from_secs(60)),
        });
        let hook = hook(HookEvent::PreTool, runner);
        match hook.pre_tool(&review("run_command")).await {
            HookDecision::Block { reasons } => {
                assert!(reasons[0].to_string().contains("timed out after 5s"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn post_tool_failures_are_recorded_not_enforced() {
        let runner = Scripted::with(Ok(CommandResult {
            success: false,
            output: "boom".into(),
        }));
        let hook = hook(HookEvent::PostTool, runner.clone());
        hook.post_tool(&review("run_command"), &ToolOutcome { success: false })
            .await;
        let records = hook.records();
        assert_eq!(records.len(), 1);
        assert!(records[0].detail.contains("boom"));
        let env: std::collections::HashMap<_, _> =
            runner.seen.lock().unwrap()[0].1.iter().cloned().collect();
        assert_eq!(env["NANNA_HOOK_OUTCOME"], "failure");
    }

    #[test]
    fn construction_rejects_unusable_hooks() {
        let runner: Arc<dyn HookCommandRunner> = Scripted::ok();
        let make = |event, argv: Vec<String>, timeout, failure| {
            CommandHook::new(
                CommandSpec {
                    name: "h",
                    event,
                    argv,
                    timeout_secs: timeout,
                    on_failure: failure,
                    tools: &[],
                    min_effect: None,
                },
                runner.clone(),
            )
        };
        let ok = || vec!["x".to_string()];
        assert!(make(HookEvent::PreSpawn, ok(), None, RuleAction::Block).is_err());
        assert!(make(HookEvent::PreTool, vec![], None, RuleAction::Block).is_err());
        assert!(make(
            HookEvent::PreTool,
            vec![String::new()],
            None,
            RuleAction::Block
        )
        .is_err());
        assert!(make(
            HookEvent::PreTool,
            vec!["A=b".into()],
            None,
            RuleAction::Block
        )
        .is_err());
        assert!(make(HookEvent::PreTool, ok(), Some(0), RuleAction::Block).is_err());
        assert!(make(HookEvent::PreTool, ok(), Some(601), RuleAction::Block).is_err());
        assert!(make(HookEvent::PreTool, ok(), None, RuleAction::Record).is_err());
        assert!(make(HookEvent::PreTool, ok(), Some(600), RuleAction::Block).is_ok());
    }

    #[test]
    fn the_container_invocation_is_env_then_argv_with_no_shell() {
        let full = env_wrapped(
            &["cargo".into(), "fmt".into()],
            &[("A".into(), "x y; $(z)".into())],
        );
        assert_eq!(full, vec!["env", "--", "A=x y; $(z)", "cargo", "fmt"]);
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        assert_eq!(truncate_utf8("aé", 2), "a");
        assert_eq!(truncate_utf8("abc", 10), "abc");
    }
}
