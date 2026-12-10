use super::{
    reason, Hook, HookDecision, HookEvent, HookRecord, HooksError, SpawnEvent, ToolOutcome,
};
use crate::action_auditor::ActionReview;
use crate::effects::EffectClass;
use async_trait::async_trait;
use glob::Pattern;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use std::sync::Mutex;

const REGEX_SIZE_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Block,
    Escalate,
    Record,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ToolFilter {
    tools: Vec<Pattern>,
    min_effect: Option<EffectClass>,
}

impl ToolFilter {
    pub(super) fn new(
        hook: &str,
        tools: &[String],
        min_effect: Option<EffectClass>,
    ) -> Result<Self, HooksError> {
        let tools = tools
            .iter()
            .map(|t| {
                Pattern::new(t).map_err(|e| {
                    HooksError::invalid(hook, format!("`{t}` is not a valid tool glob: {e}"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { tools, min_effect })
    }

    pub(super) fn matches(&self, review: &ActionReview) -> bool {
        (self.tools.is_empty() || self.tools.iter().any(|p| p.matches(&review.tool)))
            && self.min_effect.is_none_or(|min| review.effect_class >= min)
    }
}

pub(super) fn compile_regex(hook: &str, source: &str) -> Result<Regex, HooksError> {
    RegexBuilder::new(source)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| HooksError::invalid(hook, format!("`{source}` is not a valid regex: {e}")))
}

/// A declarative hook: matches a tool call or spawn request by tool name,
/// effect class and argument patterns, then blocks, escalates or records it.
/// It runs nothing, so it is deterministic and cannot be steered by the data
/// it inspects.
///
/// ```
/// use harness::hooks::{HookEvent, RuleAction, RuleHook};
///
/// let hook = RuleHook::builder("no-force-push", HookEvent::PreTool, RuleAction::Block)
///     .tools(&["run_command"])
///     .args_match(&[("command", "git push .*--force")])
///     .message("force pushes are not allowed")
///     .build()
///     .unwrap();
/// assert!(RuleHook::builder("late", HookEvent::PostTool, RuleAction::Block)
///     .build()
///     .is_err());
/// # let _ = hook;
/// ```
pub struct RuleHook {
    name: String,
    events: [HookEvent; 1],
    action: RuleAction,
    filter: ToolFilter,
    args_match: Vec<(String, Regex)>,
    subtask_match: Option<Regex>,
    message: String,
    records: Mutex<Vec<HookRecord>>,
}

pub struct RuleHookBuilder {
    name: String,
    event: HookEvent,
    action: RuleAction,
    tools: Vec<String>,
    min_effect: Option<EffectClass>,
    args_match: Vec<(String, String)>,
    subtask_match: Option<String>,
    message: Option<String>,
}

impl RuleHook {
    pub fn builder(name: &str, event: HookEvent, action: RuleAction) -> RuleHookBuilder {
        RuleHookBuilder {
            name: name.to_string(),
            event,
            action,
            tools: Vec::new(),
            min_effect: None,
            args_match: Vec::new(),
            subtask_match: None,
            message: None,
        }
    }

    fn matches_tool(&self, review: &ActionReview) -> bool {
        self.filter.matches(review)
            && self.args_match.iter().all(|(field, regex)| {
                review
                    .args
                    .get(field)
                    .and_then(|v| v.as_str())
                    .is_some_and(|text| regex.is_match(text))
            })
    }

    fn decide(&self, event: HookEvent, subagent: &str, detail: String) -> HookDecision {
        let reasons = vec![reason(&self.name, &self.message)];
        match self.action {
            RuleAction::Block => HookDecision::Block { reasons },
            RuleAction::Escalate => HookDecision::Escalate { reasons },
            RuleAction::Record => {
                self.records
                    .lock()
                    .expect("hook records poisoned")
                    .push(HookRecord {
                        hook: self.name.clone(),
                        event,
                        subagent: subagent.to_string(),
                        detail,
                    });
                HookDecision::Continue
            }
        }
    }
}

impl RuleHookBuilder {
    pub fn tools(mut self, tools: &[&str]) -> Self {
        self.tools = tools.iter().map(|t| t.to_string()).collect();
        self
    }

    pub fn min_effect(mut self, class: EffectClass) -> Self {
        self.min_effect = Some(class);
        self
    }

    pub fn args_match(mut self, pairs: &[(&str, &str)]) -> Self {
        self.args_match = pairs
            .iter()
            .map(|(f, r)| (f.to_string(), r.to_string()))
            .collect();
        self
    }

    pub fn subtask_match(mut self, regex: &str) -> Self {
        self.subtask_match = Some(regex.to_string());
        self
    }

    pub fn message(mut self, message: &str) -> Self {
        self.message = Some(message.to_string());
        self
    }

    pub fn build(self) -> Result<RuleHook, HooksError> {
        let name = self.name;
        let bad = |why: &str| Err(HooksError::invalid(&name, why));
        match self.event {
            HookEvent::PostTool if self.action != RuleAction::Record => {
                return bad("a post_tool hook runs after the tool and can only `record`");
            }
            HookEvent::PreSpawn
                if !self.tools.is_empty()
                    || self.min_effect.is_some()
                    || !self.args_match.is_empty() =>
            {
                return bad("`tools`, `min_effect` and `args_match` do not apply to pre_spawn");
            }
            HookEvent::PreTool | HookEvent::PostTool if self.subtask_match.is_some() => {
                return bad("`subtask_match` only applies to pre_spawn");
            }
            _ => {}
        }
        let filter = ToolFilter::new(&name, &self.tools, self.min_effect)?;
        let args_match = self
            .args_match
            .iter()
            .map(|(f, r)| compile_regex(&name, r).map(|re| (f.clone(), re)))
            .collect::<Result<Vec<_>, _>>()?;
        let subtask_match = self
            .subtask_match
            .as_deref()
            .map(|r| compile_regex(&name, r))
            .transpose()?;
        let message = self
            .message
            .unwrap_or_else(|| format!("matched by rule `{name}`"));
        Ok(RuleHook {
            name,
            events: [self.event],
            action: self.action,
            filter,
            args_match,
            subtask_match,
            message,
            records: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Hook for RuleHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn events(&self) -> &[HookEvent] {
        &self.events
    }

    async fn pre_spawn(&self, event: &SpawnEvent<'_>) -> HookDecision {
        let hit = self
            .subtask_match
            .as_ref()
            .is_none_or(|re| re.is_match(event.subtask));
        if hit {
            self.decide(
                HookEvent::PreSpawn,
                event.subagent,
                format!("spawn of `{}`", event.subagent),
            )
        } else {
            HookDecision::Continue
        }
    }

    async fn pre_tool(&self, review: &ActionReview) -> HookDecision {
        if self.matches_tool(review) {
            self.decide(
                HookEvent::PreTool,
                &review.identity,
                format!("call of `{}`", review.tool),
            )
        } else {
            HookDecision::Continue
        }
    }

    async fn post_tool(&self, review: &ActionReview, outcome: &ToolOutcome) {
        if self.matches_tool(review) {
            self.decide(
                HookEvent::PostTool,
                &review.identity,
                format!(
                    "`{}` {}",
                    review.tool,
                    if outcome.success {
                        "succeeded"
                    } else {
                        "failed"
                    }
                ),
            );
        }
    }

    fn records(&self) -> Vec<HookRecord> {
        self.records.lock().expect("hook records poisoned").clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskId;
    use serde_json::json;

    fn review(tool: &str, class: EffectClass, args: serde_json::Value) -> ActionReview {
        ActionReview {
            identity: "rust-implementer".into(),
            task_id: TaskId("t".into()),
            tool: tool.into(),
            args,
            effect_class: class,
            prior_actions: vec![],
        }
    }

    fn block(tools: &[&str]) -> RuleHook {
        RuleHook::builder("r", HookEvent::PreTool, RuleAction::Block)
            .tools(tools)
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn a_matching_tool_is_blocked_with_the_rule_message() {
        let hook = RuleHook::builder("r", HookEvent::PreTool, RuleAction::Block)
            .tools(&["write_*"])
            .message("no writes")
            .build()
            .unwrap();
        let decision = hook
            .pre_tool(&review("write_file", EffectClass::Workspace, json!({})))
            .await;
        match decision {
            HookDecision::Block { reasons } => {
                assert!(reasons[0].to_string().contains("no writes"));
                assert!(reasons[0].to_string().contains("hook `r`"));
            }
            other => panic!("{other:?}"),
        }
        let miss = hook
            .pre_tool(&review("read_file", EffectClass::None, json!({})))
            .await;
        assert!(miss.is_continue());
    }

    #[tokio::test]
    async fn no_tool_list_matches_every_tool() {
        let hook = block(&[]);
        for tool in ["read_file", "run_command"] {
            let d = hook
                .pre_tool(&review(tool, EffectClass::None, json!({})))
                .await;
            assert!(!d.is_continue(), "{tool}");
        }
    }

    #[tokio::test]
    async fn escalate_action_escalates() {
        let hook = RuleHook::builder("r", HookEvent::PreTool, RuleAction::Escalate)
            .build()
            .unwrap();
        let d = hook
            .pre_tool(&review("x", EffectClass::None, json!({})))
            .await;
        assert!(matches!(d, HookDecision::Escalate { .. }));
    }

    #[tokio::test]
    async fn min_effect_is_a_floor() {
        let hook = RuleHook::builder("r", HookEvent::PreTool, RuleAction::Block)
            .min_effect(EffectClass::Repository)
            .build()
            .unwrap();
        let low = hook
            .pre_tool(&review("t", EffectClass::Workspace, json!({})))
            .await;
        let at = hook
            .pre_tool(&review("t", EffectClass::Repository, json!({})))
            .await;
        let above = hook
            .pre_tool(&review("t", EffectClass::Production, json!({})))
            .await;
        assert!(low.is_continue());
        assert!(!at.is_continue());
        assert!(!above.is_continue());
    }

    #[tokio::test]
    async fn every_argument_pattern_must_match_a_string_field() {
        let hook = RuleHook::builder("r", HookEvent::PreTool, RuleAction::Block)
            .args_match(&[("command", "^git push"), ("cwd", "repo$")])
            .build()
            .unwrap();
        let hit = review(
            "run_command",
            EffectClass::Workspace,
            json!({"command": "git push origin", "cwd": "my/repo"}),
        );
        assert!(!hook.pre_tool(&hit).await.is_continue());
        for args in [
            json!({"command": "git push origin"}),
            json!({"command": "git push origin", "cwd": 3}),
            json!({"command": "ls", "cwd": "repo"}),
            json!(null),
        ] {
            let d = hook
                .pre_tool(&review("run_command", EffectClass::Workspace, args))
                .await;
            assert!(d.is_continue());
        }
    }

    #[tokio::test]
    async fn record_continues_and_keeps_a_record() {
        let hook = RuleHook::builder("audit-trail", HookEvent::PreTool, RuleAction::Record)
            .tools(&["run_command"])
            .build()
            .unwrap();
        let d = hook
            .pre_tool(&review("run_command", EffectClass::Workspace, json!({})))
            .await;
        assert!(d.is_continue());
        let records = hook.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].hook, "audit-trail");
        assert_eq!(records[0].event, HookEvent::PreTool);
        assert_eq!(records[0].subagent, "rust-implementer");
        assert!(records[0].detail.contains("run_command"));
    }

    #[tokio::test]
    async fn post_tool_records_the_outcome() {
        let hook = RuleHook::builder("after", HookEvent::PostTool, RuleAction::Record)
            .build()
            .unwrap();
        let r = review("t", EffectClass::None, json!({}));
        hook.post_tool(&r, &ToolOutcome { success: true }).await;
        hook.post_tool(&r, &ToolOutcome { success: false }).await;
        let details: Vec<_> = hook.records().into_iter().map(|r| r.detail).collect();
        assert_eq!(details, vec!["`t` succeeded", "`t` failed"]);
    }

    #[tokio::test]
    async fn pre_spawn_matches_the_subtask() {
        let hook = RuleHook::builder("no-deploy", HookEvent::PreSpawn, RuleAction::Block)
            .subtask_match("(?i)deploy")
            .build()
            .unwrap();
        let hit = SpawnEvent {
            subagent: "rust-implementer",
            subtask: "Deploy it",
            repo: "o/r",
        };
        let miss = SpawnEvent {
            subtask: "fix a bug",
            ..hit.clone()
        };
        assert!(!hook.pre_spawn(&hit).await.is_continue());
        assert!(hook.pre_spawn(&miss).await.is_continue());
        let always = RuleHook::builder("all", HookEvent::PreSpawn, RuleAction::Block)
            .build()
            .unwrap();
        assert!(!always.pre_spawn(&miss).await.is_continue());
    }

    #[test]
    fn invalid_combinations_are_rejected() {
        let cases = [
            RuleHook::builder("a", HookEvent::PostTool, RuleAction::Block).build(),
            RuleHook::builder("a", HookEvent::PostTool, RuleAction::Escalate).build(),
            RuleHook::builder("a", HookEvent::PreSpawn, RuleAction::Block)
                .tools(&["x"])
                .build(),
            RuleHook::builder("a", HookEvent::PreSpawn, RuleAction::Block)
                .min_effect(EffectClass::None)
                .build(),
            RuleHook::builder("a", HookEvent::PreSpawn, RuleAction::Block)
                .args_match(&[("a", "b")])
                .build(),
            RuleHook::builder("a", HookEvent::PreTool, RuleAction::Block)
                .subtask_match("x")
                .build(),
            RuleHook::builder("a", HookEvent::PreTool, RuleAction::Block)
                .args_match(&[("a", "(")])
                .build(),
            RuleHook::builder("a", HookEvent::PreTool, RuleAction::Block)
                .tools(&["[x"])
                .build(),
            RuleHook::builder("a", HookEvent::PreSpawn, RuleAction::Block)
                .subtask_match("(")
                .build(),
        ];
        for case in cases {
            assert!(matches!(case, Err(HooksError::InvalidHook { .. })));
        }
    }

    #[test]
    fn oversized_regexes_are_rejected() {
        let huge = format!("({}){{1000}}", "a|b|c|d".repeat(50));
        assert!(
            RuleHook::builder("a", HookEvent::PreTool, RuleAction::Block)
                .args_match(&[("x", huge.as_str())])
                .build()
                .is_err()
        );
    }
}
