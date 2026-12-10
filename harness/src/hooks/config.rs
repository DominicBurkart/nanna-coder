use super::command::{CommandHook, CommandSpec};
use super::rule::RuleHook;
use super::{
    HookCommandRunner, HookEvent, HookSet, RuleAction, Selector, SelectorError, SelectorSpec,
    ACTION_AUDIT_HOOK, SPAWN_AUDIT_HOOK,
};
use crate::effects::EffectClass;
use crate::protected::declaration_text;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;

pub const HOOKS_FILE: &str = ".nanna/hooks.toml";

pub const MAX_HOOKS_BYTES: usize = 64 * 1024;

pub const MAX_HOOKS: usize = 64;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HooksError {
    #[error("`{HOOKS_FILE}` is unreadable: {0}")]
    Unreadable(String),
    #[error("`{HOOKS_FILE}` is malformed: {0}")]
    Malformed(String),
    #[error("`{HOOKS_FILE}` is larger than {MAX_HOOKS_BYTES} bytes")]
    TooLarge,
    #[error("`{HOOKS_FILE}` declares {0} hooks, more than the {MAX_HOOKS} allowed")]
    TooMany(usize),
    #[error("hook `{hook}` is invalid: {reason}")]
    InvalidHook { hook: String, reason: String },
    #[error("hook name `{0}` is declared twice")]
    DuplicateName(String),
    #[error("hook name `{0}` is reserved for a built-in hook, which cannot be configured")]
    ReservedName(String),
    #[error("hook `{hook}`: {source}")]
    Selector {
        hook: String,
        #[source]
        source: SelectorError,
    },
    #[error("hook `{hook}` runs a command but this task has no container to run it in")]
    NoContainer { hook: String },
}

impl HooksError {
    pub(super) fn invalid(hook: &str, reason: impl ToString) -> Self {
        HooksError::InvalidHook {
            hook: hook.to_string(),
            reason: reason.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookSpec {
    name: String,
    event: HookEvent,
    #[serde(default)]
    action: Option<RuleAction>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    min_effect: Option<EffectClass>,
    #[serde(default)]
    args_match: BTreeMap<String, String>,
    #[serde(default)]
    subtask_match: Option<String>,
    #[serde(default)]
    command: Option<Vec<String>>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    on_failure: Option<RuleAction>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HooksFile {
    #[serde(default)]
    hook: Vec<HookSpec>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

/// The hooks a repository declares in `.nanna/hooks.toml`. A missing file
/// declares none; a malformed one is an error, never an empty set.
///
/// ```
/// use harness::hooks::{HookEvent, HooksConfig};
///
/// let config = HooksConfig::parse(r#"
/// [[hook]]
/// name = "no-force-push"
/// event = "pre_tool"
/// tools = ["run_command"]
/// args_match = { command = "git push .*--force" }
/// action = "block"
/// reason = "force pushes are not allowed"
/// deny = ["reviewer"]
/// "#).unwrap();
/// assert_eq!(config.names(), vec!["no-force-push"]);
/// let set = config.build(&["rust-implementer", "reviewer"], None).unwrap();
/// assert_eq!(set.applicable(HookEvent::PreTool, "rust-implementer"), vec!["no-force-push"]);
/// assert!(set.applicable(HookEvent::PreTool, "reviewer").is_empty());
/// assert!(HooksConfig::parse("[[hook]]\nname = \"x\"").is_err());
/// ```
#[derive(Debug, Default)]
pub struct HooksConfig {
    specs: Vec<HookSpec>,
}

impl HooksConfig {
    pub fn parse(text: &str) -> Result<Self, HooksError> {
        if text.len() > MAX_HOOKS_BYTES {
            return Err(HooksError::TooLarge);
        }
        let file: HooksFile =
            toml::from_str(text).map_err(|e| HooksError::Malformed(e.to_string()))?;
        if file.hook.len() > MAX_HOOKS {
            return Err(HooksError::TooMany(file.hook.len()));
        }
        let mut seen = BTreeSet::new();
        for spec in &file.hook {
            if [ACTION_AUDIT_HOOK, SPAWN_AUDIT_HOOK].contains(&spec.name.as_str()) {
                return Err(HooksError::ReservedName(spec.name.clone()));
            }
            if !valid_name(&spec.name) {
                return Err(HooksError::invalid(
                    &spec.name,
                    "names are 1-64 characters of a-z, 0-9, `-` and `_`",
                ));
            }
            if !seen.insert(spec.name.clone()) {
                return Err(HooksError::DuplicateName(spec.name.clone()));
            }
        }
        let config = Self { specs: file.hook };
        config.build_inner(None, None, true)?;
        Ok(config)
    }

    pub fn load(base: &Path) -> Result<Self, HooksError> {
        match declaration_text(base, HOOKS_FILE).map_err(HooksError::Unreadable)? {
            Some(text) => Self::parse(&text),
            None => Ok(Self::default()),
        }
    }

    pub fn names(&self) -> Vec<&str> {
        self.specs.iter().map(|s| s.name.as_str()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    pub fn build<S: AsRef<str>>(
        &self,
        catalog: &[S],
        runner: Option<Arc<dyn HookCommandRunner>>,
    ) -> Result<HookSet, HooksError> {
        let names: Vec<&str> = catalog.iter().map(AsRef::as_ref).collect();
        self.build_inner(Some(&names), runner, false)
    }

    pub fn build_unvalidated(
        &self,
        runner: Option<Arc<dyn HookCommandRunner>>,
    ) -> Result<HookSet, HooksError> {
        self.build_inner(None, runner, false)
    }

    fn build_inner(
        &self,
        catalog: Option<&[&str]>,
        runner: Option<Arc<dyn HookCommandRunner>>,
        syntax_only: bool,
    ) -> Result<HookSet, HooksError> {
        let mut set = HookSet::new();
        for spec in &self.specs {
            let selector = Selector::from_spec(&SelectorSpec {
                allow: spec.allow.clone(),
                deny: spec.deny.clone(),
            })
            .map_err(|source| HooksError::Selector {
                hook: spec.name.clone(),
                source,
            })?;
            if let Some(catalog) = catalog {
                selector
                    .validate_against(catalog)
                    .map_err(|source| HooksError::Selector {
                        hook: spec.name.clone(),
                        source,
                    })?;
            }
            match &spec.command {
                Some(argv) => {
                    if spec.action.is_some() || !spec.args_match.is_empty() || spec.reason.is_some()
                    {
                        return Err(HooksError::invalid(
                            &spec.name,
                            "a command hook takes `command`, `on_failure`, `timeout_secs`, `tools` and `min_effect`, not `action`, `args_match` or `reason`",
                        ));
                    }
                    if spec.subtask_match.is_some() {
                        return Err(HooksError::invalid(
                            &spec.name,
                            "`subtask_match` only applies to pre_spawn",
                        ));
                    }
                    let Some(runner) = runner.clone().or_else(|| {
                        syntax_only.then(|| Arc::new(NoRunner) as Arc<dyn HookCommandRunner>)
                    }) else {
                        if spec.event == HookEvent::PreSpawn {
                            return Err(HooksError::invalid(
                                &spec.name,
                                "command hooks run in a task container and cannot serve pre_spawn",
                            ));
                        }
                        return Err(HooksError::NoContainer {
                            hook: spec.name.clone(),
                        });
                    };
                    let hook = CommandHook::new(
                        CommandSpec {
                            name: &spec.name,
                            event: spec.event,
                            argv: argv.clone(),
                            timeout_secs: spec.timeout_secs,
                            on_failure: spec.on_failure.unwrap_or(RuleAction::Block),
                            tools: &spec.tools,
                            min_effect: spec.min_effect,
                        },
                        runner,
                    )?;
                    set.add(hook, selector);
                }
                None => {
                    if spec.timeout_secs.is_some() || spec.on_failure.is_some() {
                        return Err(HooksError::invalid(
                            &spec.name,
                            "`timeout_secs` and `on_failure` only apply to a command hook",
                        ));
                    }
                    let Some(action) = spec.action else {
                        return Err(HooksError::invalid(
                            &spec.name,
                            "declare an `action` (block, escalate or record) or a `command`",
                        ));
                    };
                    let tools: Vec<&str> = spec.tools.iter().map(String::as_str).collect();
                    let args: Vec<(&str, &str)> = spec
                        .args_match
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    let mut builder = RuleHook::builder(&spec.name, spec.event, action)
                        .tools(&tools)
                        .args_match(&args);
                    if let Some(class) = spec.min_effect {
                        builder = builder.min_effect(class);
                    }
                    if let Some(regex) = &spec.subtask_match {
                        builder = builder.subtask_match(regex);
                    }
                    if let Some(reason) = &spec.reason {
                        builder = builder.message(reason);
                    }
                    set.add(builder.build()?, selector);
                }
            }
        }
        Ok(set)
    }
}

struct NoRunner;

#[async_trait::async_trait]
impl HookCommandRunner for NoRunner {
    async fn run(
        &self,
        _argv: &[String],
        _env: &[(String, String)],
    ) -> Result<super::CommandResult, String> {
        Err("no container".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::command::tests::Scripted;

    const CATALOG: [&str; 3] = ["rust-implementer", "reviewer", "docs-writer"];

    fn parse(text: &str) -> HooksConfig {
        HooksConfig::parse(text).unwrap_or_else(|e| panic!("{e}"))
    }

    fn err(text: &str) -> HooksError {
        HooksConfig::parse(text).unwrap_err()
    }

    const RULE: &str = r#"
[[hook]]
name = "no-writes"
event = "pre_tool"
tools = ["write_file"]
action = "block"
reason = "read only repo"
"#;

    #[test]
    fn an_empty_file_declares_no_hooks() {
        assert!(parse("").is_empty());
        assert!(parse("# nothing\n")
            .build(&CATALOG, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_missing_file_declares_no_hooks() {
        let dir = tempfile::tempdir().unwrap();
        assert!(HooksConfig::load(dir.path()).unwrap().is_empty());
        std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
        assert!(HooksConfig::load(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn a_declared_file_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
        std::fs::write(dir.path().join(HOOKS_FILE), RULE).unwrap();
        assert_eq!(
            HooksConfig::load(dir.path()).unwrap().names(),
            ["no-writes"]
        );
    }

    #[test]
    fn an_unreadable_or_malformed_file_is_an_error_never_an_empty_set() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(HOOKS_FILE)).unwrap();
        assert!(matches!(
            HooksConfig::load(dir.path()),
            Err(HooksError::Unreadable(_))
        ));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".nanna")).unwrap();
        std::fs::write(dir.path().join(HOOKS_FILE), "[[hook").unwrap();
        assert!(matches!(
            HooksConfig::load(dir.path()),
            Err(HooksError::Malformed(_))
        ));
        std::fs::write(dir.path().join(HOOKS_FILE), [0xff, 0xfe]).unwrap();
        assert!(HooksConfig::load(dir.path()).is_err());
    }

    #[test]
    fn size_and_count_are_capped() {
        let padded = format!("{}\n{}", RULE, " ".repeat(MAX_HOOKS_BYTES));
        assert_eq!(err(&padded), HooksError::TooLarge);
        let many: String = (0..=MAX_HOOKS)
            .map(|i| {
                format!("[[hook]]\nname = \"h{i}\"\nevent = \"pre_tool\"\naction = \"record\"\n")
            })
            .collect();
        assert_eq!(err(&many), HooksError::TooMany(MAX_HOOKS + 1));
    }

    #[test]
    fn unknown_keys_events_and_actions_are_refused() {
        for bad in [
            "[[hook]]\nname=\"a\"\nevent=\"pre_tool\"\naction=\"record\"\nbogus=1\n",
            "bogus = 1\n",
            "[[hook]]\nname=\"a\"\nevent=\"on_tuesday\"\naction=\"record\"\n",
            "[[hook]]\nname=\"a\"\nevent=\"pre_tool\"\naction=\"allow\"\n",
            "[[hook]]\nname=\"a\"\nevent=\"pre_tool\"\naction=\"record\"\nmin_effect=\"huge\"\n",
        ] {
            assert!(matches!(err(bad), HooksError::Malformed(_)), "{bad}");
        }
    }

    #[test]
    fn names_must_be_valid_unique_and_not_reserved() {
        let hook = |name: &str| {
            format!("[[hook]]\nname=\"{name}\"\nevent=\"pre_tool\"\naction=\"record\"\n")
        };
        assert!(matches!(err(&hook("")), HooksError::InvalidHook { .. }));
        assert!(matches!(
            err(&hook("Has Space")),
            HooksError::InvalidHook { .. }
        ));
        assert!(matches!(
            err(&hook(&"a".repeat(65))),
            HooksError::InvalidHook { .. }
        ));
        assert_eq!(
            err(&format!("{}{}", hook("a"), hook("a"))),
            HooksError::DuplicateName("a".into())
        );
        for reserved in [ACTION_AUDIT_HOOK, SPAWN_AUDIT_HOOK] {
            assert_eq!(
                err(&hook(reserved)),
                HooksError::ReservedName(reserved.into())
            );
        }
    }

    #[test]
    fn a_hook_must_declare_what_it_does() {
        assert!(matches!(
            err("[[hook]]\nname=\"a\"\nevent=\"pre_tool\"\n"),
            HooksError::InvalidHook { .. }
        ));
        for bad in [
            "action=\"block\"\ncommand=[\"x\"]\n",
            "args_match={a=\"b\"}\ncommand=[\"x\"]\n",
            "reason=\"r\"\ncommand=[\"x\"]\n",
            "subtask_match=\"x\"\ncommand=[\"x\"]\n",
            "action=\"record\"\ntimeout_secs=3\n",
            "action=\"record\"\non_failure=\"block\"\n",
        ] {
            let text = format!("[[hook]]\nname=\"a\"\nevent=\"pre_tool\"\n{bad}");
            assert!(
                matches!(err(&text), HooksError::InvalidHook { .. }),
                "{bad}"
            );
        }
    }

    #[test]
    fn selectors_default_to_every_subagent_and_honour_allow_and_deny() {
        let all = parse(RULE).build(&CATALOG, None).unwrap();
        for name in CATALOG {
            assert_eq!(all.applicable(HookEvent::PreTool, name), ["no-writes"]);
        }
        let text = format!("{RULE}allow = [\"rust-*\", \"reviewer\"]\ndeny = [\"reviewer\"]\n");
        let narrowed = parse(&text).build(&CATALOG, None).unwrap();
        assert_eq!(
            narrowed.applicable(HookEvent::PreTool, "rust-implementer"),
            ["no-writes"]
        );
        assert!(narrowed
            .applicable(HookEvent::PreTool, "reviewer")
            .is_empty());
        assert!(narrowed
            .applicable(HookEvent::PreTool, "docs-writer")
            .is_empty());
    }

    #[test]
    fn selector_typos_fail_against_the_catalog_but_not_without_one() {
        let text = format!("{RULE}allow = [\"rust-implmenter\"]\n");
        let config = parse(&text);
        assert!(matches!(
            config.build(&CATALOG, None),
            Err(HooksError::Selector { .. })
        ));
        assert!(config.build_unvalidated(None).is_ok());
        let bad_syntax = format!("{RULE}deny = [\"a b\"]\n");
        assert!(matches!(err(&bad_syntax), HooksError::Selector { .. }));
    }

    #[test]
    fn builtin_audit_hooks_cannot_be_scoped_out_by_name_or_pattern() {
        let mut set = HookSet::new();
        let audit = crate::hooks::RuleHook::builder(
            ACTION_AUDIT_HOOK,
            HookEvent::PreTool,
            RuleAction::Record,
        )
        .build()
        .unwrap();
        set.add_mandatory(Arc::new(audit));
        for name in CATALOG {
            assert_eq!(
                set.applicable(HookEvent::PreTool, name),
                [ACTION_AUDIT_HOOK]
            );
        }
        let text = format!("[[hook]]\nname=\"{ACTION_AUDIT_HOOK}\"\nevent=\"pre_tool\"\naction=\"record\"\ndeny=[\"*\"]\n");
        assert!(matches!(err(&text), HooksError::ReservedName(_)));
    }

    #[test]
    fn command_hooks_need_a_container_runner_to_be_built() {
        let text = "[[hook]]\nname=\"fmt\"\nevent=\"post_tool\"\ncommand=[\"cargo\",\"fmt\"]\n";
        let config = parse(text);
        assert_eq!(
            config.build(&CATALOG, None).unwrap_err(),
            HooksError::NoContainer { hook: "fmt".into() }
        );
        let runner: Arc<dyn HookCommandRunner> = Scripted::ok();
        let set = config.build(&CATALOG, Some(runner)).unwrap();
        assert_eq!(set.applicable(HookEvent::PostTool, "reviewer"), ["fmt"]);
    }

    #[test]
    fn command_hooks_cannot_serve_pre_spawn() {
        let text = "[[hook]]\nname=\"x\"\nevent=\"pre_spawn\"\ncommand=[\"true\"]\n";
        assert!(matches!(err(text), HooksError::InvalidHook { .. }));
    }

    #[test]
    fn rule_hooks_need_no_container() {
        let spawn = "[[hook]]\nname=\"s\"\nevent=\"pre_spawn\"\naction=\"escalate\"\nsubtask_match=\"deploy\"\n";
        let set = parse(spawn).build(&CATALOG, None).unwrap();
        assert_eq!(set.applicable(HookEvent::PreSpawn, "reviewer"), ["s"]);
    }
}
