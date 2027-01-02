//! The `AgentIdentity` schema: TOML parsing, field-level validation and
//! system-prompt resolution.

use super::{DevLoop, IdentityError, ToolPattern};
use crate::budget::{BudgetClass, BudgetConfig, BudgetLimits};
use crate::effects::EffectClass;
use crate::hub::message::MessageReach;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// A validated agent identity together with the file it was parsed from.
///
/// Field names mirror the TOML tables; see the [module docs](super) for the
/// file format. Serialising an identity yields TOML that parses back to an
/// equal value, which [`AgentIdentity::to_toml_string`] relies on.
///
/// ```
/// use nanna::effects::EffectClass;
/// use nanna::identity::{AgentIdentity, DevLoop};
///
/// let toml = r#"
/// [identity]
/// name = "rust-implementer"
/// description = "Implements a scoped issue in a Rust workspace and opens a draft PR."
/// loop = "inner"
/// model = "gemma4:e4b"
/// system_prompt = { inline = "You implement one issue at a time." }
///
/// [scope]
/// repos = ["github.com/example/repo"]
/// paths = ["api/**", "shared/**"]
/// max_effect = "repository"
/// tools = ["read_file", "write_file", "search", "cargo_*", "git_*"]
///
/// [limits]
/// max_iterations = 200
/// max_wall_clock_secs = 3600
/// max_concurrent = 4
/// "#;
///
/// let identity = AgentIdentity::from_toml_str(toml, "rust-implementer.toml").unwrap();
/// assert_eq!(identity.name(), "rust-implementer");
/// assert_eq!(identity.identity.dev_loop, DevLoop::Inner);
/// assert_eq!(identity.scope.max_effect, EffectClass::Repository);
/// assert!(identity.allows_tool("cargo_check"));
/// assert!(!identity.allows_tool("github_pr_status"));
/// assert!(identity.allows_effect(EffectClass::Workspace));
/// assert!(!identity.allows_effect(EffectClass::Ci));
/// assert_eq!(identity.system_prompt_text().unwrap(), "You implement one issue at a time.");
///
/// let invalid = toml.replace("loop = \"inner\"", "loop = \"sideways\"");
/// let err = AgentIdentity::from_toml_str(&invalid, "rust-implementer.toml").unwrap_err();
/// assert!(err.to_string().contains("identity.loop"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(into = "RawIdentity")]
pub struct AgentIdentity {
    /// The `[identity]` table.
    pub identity: IdentitySection,
    /// The `[scope]` table.
    pub scope: ScopeSection,
    /// The `[limits]` table.
    pub limits: LimitsSection,
    source: PathBuf,
}

/// The `[identity]` table: who the agent is and what it runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySection {
    /// Catalog key; ASCII letters, digits, `-` and `_` only.
    pub name: String,
    /// One-line summary the orchestrator uses when choosing a card.
    pub description: String,
    /// SDLC stage the identity acts in (`loop` in TOML).
    pub dev_loop: DevLoop,
    /// Model name or provider/model reference.
    pub model: String,
    /// Inline prompt text or a path relative to the identity file.
    pub system_prompt: SystemPrompt,
}

/// The `system_prompt` value: a bare string is a path relative to the
/// identity file, `{ inline = "..." }` is literal prompt text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemPrompt {
    /// Literal prompt text.
    Inline(String),
    /// Relative path to a prompt file inside the identity directory.
    Path(PathBuf),
}

/// The `[scope]` table: what the agent may touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSection {
    /// Repositories the identity may be spawned against.
    pub repos: Vec<String>,
    /// Writable globs relative to the worktree root. Enforced by the file
    /// tools only: tools that run in the dev container cannot be confined to
    /// globs, so [`crate::tools::PATH_UNSCOPABLE_TOOLS`] are withheld from any
    /// identity whose paths do not include `**`.
    pub paths: Vec<String>,
    /// Readable globs; `None` leaves reads unrestricted inside the worktree.
    /// Enforced by the file tools only; setting it at all withholds
    /// [`crate::tools::PATH_UNSCOPABLE_TOOLS`] from the identity.
    pub read_paths: Option<Vec<String>>,
    /// Highest [`EffectClass`] any tool call may reach.
    pub max_effect: EffectClass,
    /// Tool-name patterns the identity may call.
    pub tools: Vec<ToolPattern>,
    /// How far the identity may message other sessions. A card that does not
    /// state it gets [`MessageReach::None`].
    pub message_reach: MessageReach,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetCeiling {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_count_per_task: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_count_per_day: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_minutes_per_task: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_minutes_per_day: Option<u64>,
}

impl BudgetCeiling {
    fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    pub fn to_limits(&self) -> BudgetLimits {
        BudgetLimits {
            max_count_per_task: self.max_count_per_task,
            max_count_per_day: self.max_count_per_day,
            max_minutes_per_task: self.max_minutes_per_task.map(|m| m as f64),
            max_minutes_per_day: self.max_minutes_per_day.map(|m| m as f64),
        }
    }
}

/// The `[limits]` table: resource ceilings per spawned agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSection {
    /// Maximum agent-loop iterations.
    pub max_iterations: usize,
    /// Maximum wall-clock seconds per run.
    pub max_wall_clock_secs: u64,
    /// Maximum concurrently running agents with this identity.
    pub max_concurrent: usize,
    #[serde(default, skip_serializing_if = "BudgetCeiling::is_unset")]
    pub ci: BudgetCeiling,
    #[serde(default, skip_serializing_if = "BudgetCeiling::is_unset")]
    pub sandbox: BudgetCeiling,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIdentity {
    identity: RawIdentitySection,
    scope: RawScopeSection,
    limits: LimitsSection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIdentitySection {
    name: String,
    description: String,
    #[serde(rename = "loop")]
    dev_loop: String,
    model: String,
    system_prompt: RawSystemPrompt,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum RawSystemPrompt {
    Path(String),
    PathTable { path: String },
    Inline { inline: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScopeSection {
    repos: Vec<String>,
    paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_paths: Option<Vec<String>>,
    max_effect: String,
    tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_reach: Option<String>,
}

impl From<AgentIdentity> for RawIdentity {
    fn from(identity: AgentIdentity) -> Self {
        let system_prompt = match identity.identity.system_prompt {
            SystemPrompt::Inline(inline) => RawSystemPrompt::Inline { inline },
            SystemPrompt::Path(path) => RawSystemPrompt::Path(path.to_string_lossy().into_owned()),
        };
        RawIdentity {
            identity: RawIdentitySection {
                name: identity.identity.name,
                description: identity.identity.description,
                dev_loop: identity.identity.dev_loop.as_str().to_string(),
                model: identity.identity.model,
                system_prompt,
            },
            scope: RawScopeSection {
                repos: identity.scope.repos,
                paths: identity.scope.paths,
                read_paths: identity.scope.read_paths,
                max_effect: identity.scope.max_effect.as_str().to_string(),
                message_reach: (identity.scope.message_reach != MessageReach::None)
                    .then(|| identity.scope.message_reach.as_str().to_string()),
                tools: identity
                    .scope
                    .tools
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            },
            limits: identity.limits,
        }
    }
}

struct Validator<'a> {
    file: &'a Path,
}

impl Validator<'_> {
    fn invalid(&self, field: impl Into<String>, reason: impl Into<String>) -> IdentityError {
        IdentityError::InvalidField {
            file: self.file.to_path_buf(),
            field: field.into(),
            reason: reason.into(),
        }
    }

    fn non_empty(&self, field: &str, value: &str) -> Result<(), IdentityError> {
        if value.trim().is_empty() {
            return Err(self.invalid(field, "must not be empty"));
        }
        Ok(())
    }

    fn name(&self, value: &str) -> Result<(), IdentityError> {
        self.non_empty("identity.name", value)?;
        let allowed = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_');
        match value.chars().find(|ch| !allowed(*ch)) {
            Some(ch) => Err(self.invalid(
                "identity.name",
                format!("contains {ch:?}; allowed: ASCII letters, digits, `-`, `_`"),
            )),
            None => Ok(()),
        }
    }

    fn relative_inside(&self, field: &str, value: &str) -> Result<(), IdentityError> {
        self.non_empty(field, value)?;
        let path = Path::new(value);
        for component in path.components() {
            match component {
                Component::RootDir | Component::Prefix(_) => {
                    return Err(
                        self.invalid(field, format!("`{value}` is absolute; paths are relative"))
                    );
                }
                Component::ParentDir => {
                    return Err(self.invalid(
                        field,
                        format!("`{value}` contains `..`, which would escape the directory"),
                    ));
                }
                Component::Normal(_) | Component::CurDir => {}
            }
        }
        Ok(())
    }

    fn path_globs(&self, field: &str, values: &[String]) -> Result<(), IdentityError> {
        for (index, value) in values.iter().enumerate() {
            let field = format!("{field}[{index}]");
            self.relative_inside(&field, value)?;
            glob::Pattern::new(value).map_err(|e| {
                self.invalid(&field, format!("`{value}` is not a valid glob: {}", e.msg))
            })?;
        }
        Ok(())
    }

    fn repos(&self, values: &[String]) -> Result<(), IdentityError> {
        for (index, value) in values.iter().enumerate() {
            let field = format!("scope.repos[{index}]");
            self.non_empty(&field, value)?;
            if value.chars().any(char::is_whitespace) {
                return Err(self.invalid(field, format!("`{value}` contains whitespace")));
            }
        }
        Ok(())
    }

    fn tools(&self, values: &[String]) -> Result<Vec<ToolPattern>, IdentityError> {
        let mut patterns = Vec::with_capacity(values.len());
        for (index, value) in values.iter().enumerate() {
            let pattern = ToolPattern::new(value)
                .map_err(|e| self.invalid(format!("scope.tools[{index}]"), e.to_string()))?;
            patterns.push(pattern);
        }
        Ok(patterns)
    }

    fn system_prompt(&self, raw: RawSystemPrompt) -> Result<SystemPrompt, IdentityError> {
        const FIELD: &str = "identity.system_prompt";
        match raw {
            RawSystemPrompt::Inline { inline } => {
                self.non_empty(FIELD, &inline)?;
                Ok(SystemPrompt::Inline(inline))
            }
            RawSystemPrompt::Path(path) | RawSystemPrompt::PathTable { path } => {
                self.relative_inside(FIELD, &path)?;
                Ok(SystemPrompt::Path(PathBuf::from(path)))
            }
        }
    }

    fn within_host(
        &self,
        table: &str,
        ceiling: &BudgetCeiling,
        host: &BudgetLimits,
    ) -> Result<(), IdentityError> {
        let counts = [
            (
                "max_count_per_task",
                ceiling.max_count_per_task,
                host.max_count_per_task,
            ),
            (
                "max_count_per_day",
                ceiling.max_count_per_day,
                host.max_count_per_day,
            ),
        ];
        for (key, own, host) in counts {
            if let (Some(own), Some(host)) = (own, host) {
                if own > host {
                    return Err(self.invalid(
                        format!("{table}.{key}"),
                        format!("{own} exceeds the host ceiling of {host}"),
                    ));
                }
            }
        }
        let minutes = [
            (
                "max_minutes_per_task",
                ceiling.max_minutes_per_task,
                host.max_minutes_per_task,
            ),
            (
                "max_minutes_per_day",
                ceiling.max_minutes_per_day,
                host.max_minutes_per_day,
            ),
        ];
        for (key, own, host) in minutes {
            if let (Some(own), Some(host)) = (own, host) {
                if own as f64 > host {
                    return Err(self.invalid(
                        format!("{table}.{key}"),
                        format!("{own} exceeds the host ceiling of {host}"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn positive(&self, field: &str, value: u64) -> Result<(), IdentityError> {
        if value == 0 {
            return Err(self.invalid(field, "must be greater than zero"));
        }
        Ok(())
    }

    fn validate(&self, raw: RawIdentity) -> Result<AgentIdentity, IdentityError> {
        self.name(&raw.identity.name)?;
        self.non_empty("identity.description", &raw.identity.description)?;
        let dev_loop = raw
            .identity
            .dev_loop
            .parse::<DevLoop>()
            .map_err(|e| self.invalid("identity.loop", e.to_string()))?;
        self.non_empty("identity.model", &raw.identity.model)?;
        let system_prompt = self.system_prompt(raw.identity.system_prompt)?;

        self.repos(&raw.scope.repos)?;
        self.path_globs("scope.paths", &raw.scope.paths)?;
        if let Some(read_paths) = &raw.scope.read_paths {
            self.path_globs("scope.read_paths", read_paths)?;
        }
        let max_effect = raw.scope.max_effect.parse::<EffectClass>().map_err(|e| {
            self.invalid(
                "scope.max_effect",
                format!("{e}; expected one of {}", effect_names()),
            )
        })?;
        let message_reach = match &raw.scope.message_reach {
            None => MessageReach::None,
            Some(name) => name.parse::<MessageReach>().map_err(|()| {
                self.invalid(
                    "scope.message_reach",
                    format!("expected one of {}", reach_names()),
                )
            })?,
        };
        let tools = self.tools(&raw.scope.tools)?;

        self.positive("limits.max_iterations", raw.limits.max_iterations as u64)?;
        self.positive("limits.max_wall_clock_secs", raw.limits.max_wall_clock_secs)?;
        self.positive("limits.max_concurrent", raw.limits.max_concurrent as u64)?;
        let host = BudgetConfig::default();
        self.within_host("limits.ci", &raw.limits.ci, &host.ci)?;
        self.within_host("limits.sandbox", &raw.limits.sandbox, &host.sandbox)?;
        let source = self.file.to_path_buf();

        let identity = AgentIdentity {
            identity: IdentitySection {
                name: raw.identity.name,
                description: raw.identity.description,
                dev_loop,
                model: raw.identity.model,
                system_prompt,
            },
            scope: ScopeSection {
                repos: raw.scope.repos,
                paths: raw.scope.paths,
                read_paths: raw.scope.read_paths,
                max_effect,
                tools,
                message_reach,
            },
            limits: raw.limits,
            source,
        };
        match crate::verify::ceiling_violation(&identity) {
            Some(reason) => Err(self.invalid("scope.max_effect", reason)),
            None => Ok(identity),
        }
    }
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> IdentityError + '_ {
    move |source| IdentityError::Io {
        file: path.to_path_buf(),
        source,
    }
}

fn reach_names() -> String {
    MessageReach::ALL
        .iter()
        .map(|reach| reach.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn effect_names() -> String {
    EffectClass::ALL
        .iter()
        .map(|c| c.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

impl AgentIdentity {
    /// Parse and validate identity TOML. `file` labels errors and anchors a
    /// relative `system_prompt` path; it does not have to exist.
    ///
    /// Field-level problems are reported as
    /// [`IdentityError::InvalidField`] naming the TOML key (`identity.loop`,
    /// `scope.tools[3]`, ...); malformed TOML and unknown keys are
    /// [`IdentityError::Parse`].
    pub fn from_toml_str(src: &str, file: impl AsRef<Path>) -> Result<Self, IdentityError> {
        let file = file.as_ref();
        let raw: RawIdentity = toml::from_str(src).map_err(|e| IdentityError::Parse {
            file: file.to_path_buf(),
            message: e.to_string(),
        })?;
        Validator { file }.validate(raw)
    }

    /// Read, parse and validate an identity file, and resolve its system
    /// prompt so that a missing prompt file or one outside the identity
    /// directory is rejected at load time.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, IdentityError> {
        let path = path.as_ref();
        let src = fs::read_to_string(path).map_err(io(path))?;
        let identity = Self::from_toml_str(&src, path)?;
        identity.system_prompt_text()?;
        Ok(identity)
    }

    /// Construct an identity from already-typed sections, running the same
    /// validation as [`AgentIdentity::from_toml_str`].
    pub fn new(
        identity: IdentitySection,
        scope: ScopeSection,
        limits: LimitsSection,
        file: impl AsRef<Path>,
    ) -> Result<Self, IdentityError> {
        let file = file.as_ref();
        let source = file.to_path_buf();
        let typed = AgentIdentity {
            identity,
            scope,
            limits,
            source,
        };
        Validator { file }.validate(RawIdentity::from(typed))
    }

    /// Catalog key (`identity.name`).
    pub fn name(&self) -> &str {
        &self.identity.name
    }

    /// The file this identity was parsed from, as given to the constructor.
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// Directory that anchors a relative `system_prompt` path.
    pub fn source_dir(&self) -> &Path {
        match self.source.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        }
    }

    /// Whether `tool_name` matches any `scope.tools` pattern.
    pub fn allows_tool(&self, tool_name: &str) -> bool {
        self.scope
            .tools
            .iter()
            .any(|pattern| pattern.matches(tool_name))
    }

    /// Whether `[scope]` restricts paths: `scope.paths` does not include
    /// `**`, or `scope.read_paths` is set at all. Tools that run shell
    /// commands or repository code cannot be confined to globs, so the registry refuses
    /// them for such an identity (see [`crate::tools::PATH_UNSCOPABLE_TOOLS`]).
    ///
    /// ```
    /// use nanna::identity::AgentIdentity;
    ///
    /// let toml = r#"
    /// [identity]
    /// name = "narrow"
    /// description = "Writes under src only."
    /// loop = "inner"
    /// model = "m"
    /// system_prompt = { inline = "Write." }
    ///
    /// [scope]
    /// repos = ["github.com/example/repo"]
    /// paths = ["src/**"]
    /// max_effect = "workspace"
    /// tools = ["run_command"]
    ///
    /// [limits]
    /// max_iterations = 1
    /// max_wall_clock_secs = 1
    /// max_concurrent = 1
    /// "#;
    /// let narrow = AgentIdentity::from_toml_str(toml, "narrow.toml").unwrap();
    /// assert!(narrow.restricts_paths());
    /// let open = AgentIdentity::from_toml_str(&toml.replace("src/**", "**"), "open.toml").unwrap();
    /// assert!(!open.restricts_paths());
    /// ```
    pub fn restricts_paths(&self) -> bool {
        self.scope.read_paths.is_some() || !self.scope.paths.iter().any(|glob| glob == "**")
    }

    /// Whether `class` is at or below `scope.max_effect`.
    pub fn allows_effect(&self, class: EffectClass) -> bool {
        class <= self.scope.max_effect
    }

    pub(crate) fn check_untrusted_prompt(&self) -> Result<(), IdentityError> {
        match &self.identity.system_prompt {
            SystemPrompt::Path(path) => {
                super::catalog::check_untrusted(&self.source_dir().join(path))
            }
            SystemPrompt::Inline(_) => Ok(()),
        }
    }

    /// The system prompt text: inline text as written, or the contents of
    /// the prompt file. A file path must canonicalise to a location inside
    /// the identity directory, so symlinks cannot escape it either.
    pub fn system_prompt_text(&self) -> Result<String, IdentityError> {
        let relative = match &self.identity.system_prompt {
            SystemPrompt::Inline(text) => return Ok(text.clone()),
            SystemPrompt::Path(path) => path,
        };
        let dir = self
            .source_dir()
            .canonicalize()
            .map_err(io(self.source_dir()))?;
        let prompt_path = self.source_dir().join(relative);
        let resolved = prompt_path.canonicalize().map_err(io(&prompt_path))?;
        if !resolved.starts_with(&dir) {
            return Err(IdentityError::PromptOutsideDirectory {
                file: self.source.clone(),
                path: relative.clone(),
                dir,
            });
        }
        fs::read_to_string(&resolved).map_err(io(&resolved))
    }

    #[doc = r#"```
use nanna::budget::BudgetClass;
use nanna::identity::AgentIdentity;

let src = "[identity]\nname = \"a\"\ndescription = \"d\"\nloop = \"middle\"\nmodel = \"m\"\nsystem_prompt = { inline = \"p\" }\n[scope]\nrepos = [\"github.com/o/n\"]\npaths = [\"**\"]\nmax_effect = \"ci\"\ntools = [\"ci_status\"]\n[limits]\nmax_iterations = 1\nmax_wall_clock_secs = 1\nmax_concurrent = 1\n[limits.ci]\nmax_count_per_task = 2\n";
let identity = AgentIdentity::from_toml_str(src, "agents/a.toml").unwrap();
assert_eq!(identity.budget_limits(BudgetClass::Ci).max_count_per_task, Some(2));
assert_eq!(identity.budget_limits(BudgetClass::Sandbox).max_count_per_task, None);
```
"#]
    pub fn budget_limits(&self, class: BudgetClass) -> BudgetLimits {
        match class {
            BudgetClass::Ci => self.limits.ci.to_limits(),
            BudgetClass::Sandbox => self.limits.sandbox.to_limits(),
        }
    }

    /// Serialise back to TOML that [`AgentIdentity::from_toml_str`] accepts.
    pub fn to_toml_string(&self) -> Result<String, toml::ser::Error> {
        toml::to_string(self)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    pub(crate) const EXAMPLE: &str = r#"
[identity]
name = "rust-implementer"
description = "Implements a scoped issue in a Rust workspace and opens a draft PR."
loop = "inner"
model = "gemma4:e4b"
system_prompt = "prompts/rust-implementer.md"

[scope]
repos = ["github.com/example/repo"]
paths = ["api/**", "shared/**"]
max_effect = "repository"
tools = ["read_file", "write_file", "search", "cargo_*", "git_*"]

[limits]
max_iterations = 200
max_wall_clock_secs = 3600
max_concurrent = 4
"#;

    pub(crate) fn example() -> AgentIdentity {
        AgentIdentity::from_toml_str(EXAMPLE, "agents/rust-implementer.toml").unwrap()
    }

    pub(crate) fn runnable_example() -> AgentIdentity {
        let mut identity = example();
        identity.identity.system_prompt = SystemPrompt::Inline("Implement the task.".to_string());
        identity
    }

    fn with(replace: &str, by: &str) -> Result<AgentIdentity, IdentityError> {
        assert!(EXAMPLE.contains(replace), "{replace} not in EXAMPLE");
        AgentIdentity::from_toml_str(
            &EXAMPLE.replace(replace, by),
            "agents/rust-implementer.toml",
        )
    }

    fn invalid_field(result: Result<AgentIdentity, IdentityError>) -> (String, String) {
        let err = result.unwrap_err();
        assert!(
            matches!(&err, IdentityError::InvalidField { file, .. } if *file == Path::new("agents/rust-implementer.toml")),
            "expected InvalidField, got {err:?}"
        );
        let mut parts = (String::new(), String::new());
        if let IdentityError::InvalidField { field, reason, .. } = err {
            parts = (field, reason);
        }
        parts
    }

    #[test]
    fn parses_the_issue_example() {
        let identity = example();
        assert_eq!(identity.name(), "rust-implementer");
        assert_eq!(
            identity.identity.description,
            "Implements a scoped issue in a Rust workspace and opens a draft PR."
        );
        assert_eq!(identity.identity.dev_loop, DevLoop::Inner);
        assert_eq!(identity.identity.model, "gemma4:e4b");
        assert_eq!(
            identity.identity.system_prompt,
            SystemPrompt::Path(PathBuf::from("prompts/rust-implementer.md"))
        );
        assert_eq!(identity.scope.repos, vec!["github.com/example/repo"]);
        assert_eq!(identity.scope.paths, vec!["api/**", "shared/**"]);
        assert_eq!(identity.scope.read_paths, None);
        assert_eq!(identity.scope.max_effect, EffectClass::Repository);
        let tools: Vec<&str> = identity
            .scope
            .tools
            .iter()
            .map(ToolPattern::as_str)
            .collect();
        assert_eq!(
            tools,
            vec!["read_file", "write_file", "search", "cargo_*", "git_*"]
        );
        assert_eq!(
            identity.limits,
            LimitsSection {
                max_iterations: 200,
                max_wall_clock_secs: 3600,
                max_concurrent: 4,
                ..Default::default()
            }
        );
        assert_eq!(identity.source(), Path::new("agents/rust-implementer.toml"));
        assert_eq!(identity.source_dir(), Path::new("agents"));
    }

    #[test]
    fn source_dir_of_a_bare_file_name_is_the_current_directory() {
        let identity = AgentIdentity::from_toml_str(EXAMPLE, "rust-implementer.toml").unwrap();
        assert_eq!(identity.source_dir(), Path::new("."));
    }

    #[test]
    fn allows_tool_follows_scope_patterns() {
        let identity = example();
        for allowed in [
            "read_file",
            "write_file",
            "search",
            "cargo_check",
            "cargo_deny",
            "git_status",
            "git_diff",
        ] {
            assert!(identity.allows_tool(allowed), "{allowed}");
        }
        for denied in [
            "run_command",
            "github_pr_status",
            "list_directory",
            "cargo",
            "echo",
        ] {
            assert!(!identity.allows_tool(denied), "{denied}");
        }
    }

    #[test]
    fn allows_effect_is_bounded_by_max_effect() {
        let identity = example();
        for class in EffectClass::ALL {
            assert_eq!(
                identity.allows_effect(class),
                class <= EffectClass::Repository,
                "{class}"
            );
        }
    }

    #[test]
    fn inline_and_table_forms_of_system_prompt_are_accepted() {
        let inline = with(
            "system_prompt = \"prompts/rust-implementer.md\"",
            "system_prompt = { inline = \"Be brief.\" }",
        )
        .unwrap();
        assert_eq!(
            inline.identity.system_prompt,
            SystemPrompt::Inline("Be brief.".to_string())
        );
        assert_eq!(inline.system_prompt_text().unwrap(), "Be brief.");
        let table = with(
            "system_prompt = \"prompts/rust-implementer.md\"",
            "system_prompt = { path = \"p.md\" }",
        )
        .unwrap();
        assert_eq!(
            table.identity.system_prompt,
            SystemPrompt::Path(PathBuf::from("p.md"))
        );
    }

    #[test]
    fn read_paths_are_optional_and_validated() {
        let identity = with(
            "paths = [\"api/**\", \"shared/**\"]",
            "paths = [\"api/**\"]\nread_paths = [\"docs/**\"]",
        )
        .unwrap();
        assert_eq!(identity.scope.read_paths, Some(vec!["docs/**".to_string()]));
        let (field, reason) = invalid_field(with(
            "paths = [\"api/**\", \"shared/**\"]",
            "paths = [\"api/**\"]\nread_paths = [\"docs/**\", \"../secrets\"]",
        ));
        assert_eq!(field, "scope.read_paths[1]");
        assert!(reason.contains(".."), "{reason}");
    }

    #[test]
    fn malformed_toml_and_unknown_keys_are_parse_errors() {
        for src in [
            "not toml at all = = =",
            &format!("{EXAMPLE}\n[extra]\nx = 1"),
            &EXAMPLE.replace("max_concurrent", "max_concurrency"),
            &EXAMPLE.replace("[limits]", "[limitz]"),
        ] {
            let err = AgentIdentity::from_toml_str(src, "agents/x.toml").unwrap_err();
            assert!(
                matches!(&err, IdentityError::Parse { file, message } if *file == Path::new("agents/x.toml") && !message.is_empty()),
                "expected Parse error, got {err:?}"
            );
        }
        let err = AgentIdentity::from_toml_str("", "agents/x.toml").unwrap_err();
        assert!(err.to_string().starts_with("agents/x.toml: "), "{err}");
    }

    #[test]
    fn unsupported_system_prompt_shape_is_a_parse_error() {
        let result = with(
            "system_prompt = \"prompts/rust-implementer.md\"",
            "system_prompt = 42",
        );
        assert!(
            matches!(result, Err(IdentityError::Parse { .. })),
            "{result:?}"
        );
    }

    #[test]
    fn unknown_loop_names_the_field() {
        let (field, reason) = invalid_field(with("loop = \"inner\"", "loop = \"sideways\""));
        assert_eq!(field, "identity.loop");
        assert_eq!(
            reason,
            "unknown loop `sideways`; expected one of inner, middle, outer"
        );
    }

    #[test]
    fn unknown_max_effect_names_the_field() {
        let (field, reason) = invalid_field(with(
            "max_effect = \"repository\"",
            "max_effect = \"galaxy\"",
        ));
        assert_eq!(field, "scope.max_effect");
        assert_eq!(reason, "unknown effect class: galaxy; expected one of none, workspace, repository, ci, sandbox, production");
    }

    #[test]
    fn empty_or_malformed_names_are_rejected() {
        let (field, reason) = invalid_field(with("name = \"rust-implementer\"", "name = \"\""));
        assert_eq!(
            (field.as_str(), reason.as_str()),
            ("identity.name", "must not be empty")
        );
        let (field, reason) = invalid_field(with("name = \"rust-implementer\"", "name = \"   \""));
        assert_eq!(
            (field.as_str(), reason.as_str()),
            ("identity.name", "must not be empty")
        );
        let (field, reason) = invalid_field(with(
            "name = \"rust-implementer\"",
            "name = \"rust implementer\"",
        ));
        assert_eq!(field, "identity.name");
        assert!(reason.contains("' '"), "{reason}");
        let (field, _) = invalid_field(with("name = \"rust-implementer\"", "name = \"a/b\""));
        assert_eq!(field, "identity.name");
    }

    #[test]
    fn empty_description_and_model_are_rejected() {
        let (field, _) = invalid_field(with(
            "description = \"Implements a scoped issue in a Rust workspace and opens a draft PR.\"",
            "description = \"\"",
        ));
        assert_eq!(field, "identity.description");
        let (field, _) = invalid_field(with("model = \"gemma4:e4b\"", "model = \" \""));
        assert_eq!(field, "identity.model");
    }

    #[test]
    fn system_prompt_paths_that_escape_the_directory_are_rejected() {
        for escaping in ["../other/prompt.md", "prompts/../../x.md", "/etc/passwd"] {
            let (field, reason) = invalid_field(with(
                "system_prompt = \"prompts/rust-implementer.md\"",
                &format!("system_prompt = \"{escaping}\""),
            ));
            assert_eq!(field, "identity.system_prompt", "{escaping}");
            assert!(reason.contains(escaping), "{reason}");
        }
        let (field, _) = invalid_field(with(
            "system_prompt = \"prompts/rust-implementer.md\"",
            "system_prompt = \"\"",
        ));
        assert_eq!(field, "identity.system_prompt");
        let (field, _) = invalid_field(with(
            "system_prompt = \"prompts/rust-implementer.md\"",
            "system_prompt = { inline = \"\" }",
        ));
        assert_eq!(field, "identity.system_prompt");
    }

    #[test]
    fn bad_path_globs_are_rejected_with_index() {
        let (field, reason) = invalid_field(with(
            "paths = [\"api/**\", \"shared/**\"]",
            "paths = [\"api/**\", \"shared/[\"]",
        ));
        assert_eq!(field, "scope.paths[1]");
        assert!(reason.contains("not a valid glob"), "{reason}");
        let (field, reason) = invalid_field(with(
            "paths = [\"api/**\", \"shared/**\"]",
            "paths = [\"/abs/**\"]",
        ));
        assert_eq!(field, "scope.paths[0]");
        assert!(reason.contains("absolute"), "{reason}");
        let (field, _) = invalid_field(with(
            "paths = [\"api/**\", \"shared/**\"]",
            "paths = [\"\"]",
        ));
        assert_eq!(field, "scope.paths[0]");
    }

    #[test]
    fn bad_repos_are_rejected_with_index() {
        let (field, _) = invalid_field(with(
            "repos = [\"github.com/example/repo\"]",
            "repos = [\"github.com/example/repo\", \"\"]",
        ));
        assert_eq!(field, "scope.repos[1]");
        let (field, reason) = invalid_field(with(
            "repos = [\"github.com/example/repo\"]",
            "repos = [\"github.com/example repo\"]",
        ));
        assert_eq!(field, "scope.repos[0]");
        assert!(reason.contains("whitespace"), "{reason}");
    }

    #[test]
    fn bad_tool_patterns_are_rejected_with_index() {
        let (field, reason) = invalid_field(with(
            "tools = [\"read_file\", \"write_file\", \"search\", \"cargo_*\", \"git_*\"]",
            "tools = [\"read_file\", \"cargo [\"]",
        ));
        assert_eq!(field, "scope.tools[1]");
        assert!(reason.contains("cargo ["), "{reason}");
        let (field, reason) = invalid_field(with(
            "tools = [\"read_file\", \"write_file\", \"search\", \"cargo_*\", \"git_*\"]",
            "tools = [\"\"]",
        ));
        assert_eq!(field, "scope.tools[0]");
        assert_eq!(reason, "tool pattern is empty");
    }

    #[test]
    fn zero_limits_are_rejected() {
        for (key, field) in [
            ("max_iterations = 200", "limits.max_iterations"),
            ("max_wall_clock_secs = 3600", "limits.max_wall_clock_secs"),
            ("max_concurrent = 4", "limits.max_concurrent"),
        ] {
            let zeroed = format!("{} = 0", key.split(' ').next().unwrap());
            let (got, reason) = invalid_field(with(key, &zeroed));
            assert_eq!(got, field);
            assert_eq!(reason, "must be greater than zero");
        }
        assert!(matches!(
            with("max_concurrent = 4", "max_concurrent = -1"),
            Err(IdentityError::Parse { .. })
        ));
    }

    #[test]
    fn error_display_names_file_field_and_reason() {
        let err = with("loop = \"inner\"", "loop = \"x\"").unwrap_err();
        assert_eq!(err.to_string(), "agents/rust-implementer.toml: invalid `identity.loop`: unknown loop `x`; expected one of inner, middle, outer");
    }

    #[test]
    fn new_runs_validation() {
        let example = example();
        let rebuilt = AgentIdentity::new(
            example.identity.clone(),
            example.scope.clone(),
            example.limits,
            example.source(),
        )
        .unwrap();
        assert_eq!(rebuilt, example);
        let mut limits = example.limits;
        limits.max_concurrent = 0;
        let err = AgentIdentity::new(
            example.identity.clone(),
            example.scope.clone(),
            limits,
            "x.toml",
        )
        .unwrap_err();
        assert!(
            matches!(err, IdentityError::InvalidField { ref field, .. } if field == "limits.max_concurrent"),
            "{err}"
        );
    }

    #[test]
    fn a_card_without_message_reach_gets_none() {
        assert_eq!(example().scope.message_reach, MessageReach::None);
    }

    #[test]
    fn message_reach_parses_each_value() {
        for reach in MessageReach::ALL {
            let by = format!("max_effect = \"repository\"\nmessage_reach = \"{reach}\"");
            let identity = with("max_effect = \"repository\"", &by).unwrap();
            assert_eq!(identity.scope.message_reach, reach);
        }
    }

    #[test]
    fn an_unknown_message_reach_names_the_field_and_fails() {
        let by = "max_effect = \"repository\"\nmessage_reach = \"everyone\"";
        let (field, reason) = invalid_field(with("max_effect = \"repository\"", by));
        assert_eq!(field, "scope.message_reach");
        assert!(reason.contains("none, lineage, root"), "{reason}");
    }

    #[test]
    fn message_reach_round_trips_and_none_is_omitted() {
        let mut identity = example();
        assert!(!identity.to_toml_string().unwrap().contains("message_reach"));
        for reach in MessageReach::ALL {
            identity.scope.message_reach = reach;
            let toml = identity.to_toml_string().unwrap();
            let back = AgentIdentity::from_toml_str(&toml, identity.source()).unwrap();
            assert_eq!(back, identity);
            assert_eq!(toml.contains("message_reach"), reach != MessageReach::None);
        }
    }

    #[test]
    fn to_toml_string_round_trips_the_example() {
        let identity = example();
        let toml = identity.to_toml_string().unwrap();
        assert!(toml.contains("loop = \"inner\""), "{toml}");
        assert!(toml.contains("max_effect = \"repository\""), "{toml}");
        assert!(!toml.contains("read_paths"), "{toml}");
        let back = AgentIdentity::from_toml_str(&toml, identity.source()).unwrap();
        assert_eq!(back, identity);
    }

    #[test]
    fn load_reads_file_and_resolves_prompt() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("prompts")).unwrap();
        fs::write(
            dir.path().join("prompts/rust-implementer.md"),
            "# Implementer\n",
        )
        .unwrap();
        let file = dir.path().join("rust-implementer.toml");
        fs::write(&file, EXAMPLE).unwrap();
        let identity = AgentIdentity::load(&file).unwrap();
        assert_eq!(identity.source(), file);
        assert_eq!(identity.system_prompt_text().unwrap(), "# Implementer\n");
    }

    #[test]
    fn load_reports_missing_identity_file_and_missing_prompt_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        let err = AgentIdentity::load(&missing).unwrap_err();
        assert!(
            matches!(&err, IdentityError::Io { file, source } if *file == missing && source.kind() == std::io::ErrorKind::NotFound),
            "expected Io error, got {err:?}"
        );
        let identity_file = dir.path().join("rust-implementer.toml");
        fs::write(&identity_file, EXAMPLE).unwrap();
        let err = AgentIdentity::load(&identity_file).unwrap_err();
        assert!(
            matches!(&err, IdentityError::Io { file, .. } if *file == dir.path().join("prompts/rust-implementer.md")),
            "expected Io error, got {err:?}"
        );
    }

    #[test]
    fn load_propagates_validation_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.toml");
        fs::write(&file, EXAMPLE.replace("loop = \"inner\"", "loop = \"x\"")).unwrap();
        let err = AgentIdentity::load(&file).unwrap_err();
        assert!(
            matches!(err, IdentityError::InvalidField { ref field, .. } if field == "identity.loop"),
            "{err}"
        );
    }

    #[test]
    fn prompt_text_fails_when_identity_directory_is_missing() {
        let identity =
            AgentIdentity::from_toml_str(EXAMPLE, "/nonexistent-dir-for-identity-test/x.toml")
                .unwrap();
        let err = identity.system_prompt_text().unwrap_err();
        assert!(
            matches!(&err, IdentityError::Io { file, .. } if *file == Path::new("/nonexistent-dir-for-identity-test")),
            "expected Io error, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_prompt_outside_directory_is_rejected() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.md"), "secret").unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("prompts")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.md"),
            dir.path().join("prompts/rust-implementer.md"),
        )
        .unwrap();
        let file = dir.path().join("rust-implementer.toml");
        fs::write(&file, EXAMPLE).unwrap();
        let err = AgentIdentity::load(&file).unwrap_err();
        assert!(
            matches!(&err, IdentityError::PromptOutsideDirectory { file: reported, path, dir: reported_dir } if *reported == file && *path == Path::new("prompts/rust-implementer.md") && *reported_dir == dir.path().canonicalize().unwrap()),
            "expected PromptOutsideDirectory, got {err:?}"
        );
    }

    pub(crate) fn name_strategy() -> impl Strategy<Value = String> {
        "[a-zA-Z0-9][a-zA-Z0-9_-]{0,20}"
    }

    pub(crate) fn text_strategy() -> impl Strategy<Value = String> {
        "[a-zA-Z0-9 ,.!?'\"\\\\:/#\n\t-]{1,60}".prop_filter("non-blank", |s| !s.trim().is_empty())
    }

    pub(crate) fn path_glob_strategy() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9_.-]{0,8}(/([a-z0-9][a-z0-9_.?-]{0,7}|\\*|\\*\\*|[a-z]{1,4}\\*)){0,3}"
    }

    pub(crate) fn repo_strategy() -> impl Strategy<Value = String> {
        "github\\.com/[a-z][a-z0-9-]{0,10}/[a-z][a-z0-9-]{0,10}"
    }

    pub(crate) fn tool_pattern_strategy() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9_]{0,10}\\*?"
    }

    pub(crate) fn unique_list(
        item: impl Strategy<Value = String>,
        max: usize,
    ) -> impl Strategy<Value = Vec<String>> {
        prop::collection::btree_set(item, 0..=max)
            .prop_map(|set: BTreeSet<String>| set.into_iter().collect())
    }

    pub(crate) fn any_identity() -> impl Strategy<Value = AgentIdentity> {
        let system_prompt = prop_oneof![
            text_strategy().prop_map(SystemPrompt::Inline),
            path_glob_strategy().prop_map(|p| SystemPrompt::Path(PathBuf::from(p)))
        ];
        let identity = (
            name_strategy(),
            text_strategy(),
            prop::sample::select(DevLoop::ALL.to_vec()),
            "[a-z0-9:./-]{1,20}",
            system_prompt,
        )
            .prop_map(|(name, description, dev_loop, model, system_prompt)| {
                IdentitySection {
                    name,
                    description,
                    dev_loop,
                    model,
                    system_prompt,
                }
            });
        let scope = (
            unique_list(repo_strategy(), 3),
            unique_list(path_glob_strategy(), 4),
            prop::option::of(unique_list(path_glob_strategy(), 4)),
            prop::sample::select(EffectClass::ALL.to_vec()),
            unique_list(tool_pattern_strategy(), 5),
            prop::sample::select(MessageReach::ALL.to_vec()),
        )
            .prop_map(
                |(repos, paths, read_paths, max_effect, tools, message_reach)| ScopeSection {
                    repos,
                    paths,
                    read_paths,
                    max_effect,
                    message_reach,
                    tools: tools.iter().map(|t| ToolPattern::new(t).unwrap()).collect(),
                },
            );
        let limits = (1usize..=10_000, 1u64..=1_000_000, 1usize..=64).prop_map(
            |(max_iterations, max_wall_clock_secs, max_concurrent)| LimitsSection {
                max_iterations,
                max_wall_clock_secs,
                max_concurrent,
                ..Default::default()
            },
        );
        (identity, scope, limits).prop_map(|(identity, scope, limits)| {
            AgentIdentity::new(identity, scope, limits, "agents/generated.toml").unwrap()
        })
    }

    proptest! {
        #[test]
        fn any_valid_identity_round_trips_through_toml(identity in any_identity()) {
            let toml = identity.to_toml_string().unwrap();
            let back = AgentIdentity::from_toml_str(&toml, identity.source()).unwrap();
            prop_assert_eq!(back, identity);
        }

        #[test]
        fn allows_effect_agrees_with_ordering(identity in any_identity(), class in prop::sample::select(EffectClass::ALL.to_vec())) {
            prop_assert_eq!(identity.allows_effect(class), class <= identity.scope.max_effect);
        }

        #[test]
        fn allows_tool_agrees_with_pattern_matching(identity in any_identity(), tool in "[a-z][a-z0-9_]{0,12}") {
            let expected = identity.scope.tools.iter().any(|p| p.matches(&tool));
            prop_assert_eq!(identity.allows_tool(&tool), expected);
        }
    }

    const LIMITS_TAIL: &str = "max_concurrent = 4\n";

    fn with_budget(tables: &str) -> Result<AgentIdentity, IdentityError> {
        with(LIMITS_TAIL, &format!("{LIMITS_TAIL}{tables}"))
    }

    #[test]
    fn budget_ceilings_default_to_unset_and_parse_per_class() {
        let plain = example();
        assert_eq!(plain.limits.ci, BudgetCeiling::default());
        assert_eq!(plain.limits.sandbox, BudgetCeiling::default());
        assert_eq!(
            plain.budget_limits(crate::budget::BudgetClass::Ci),
            crate::budget::BudgetLimits::UNLIMITED
        );
        let tuned = with_budget(
            "\n[limits.ci]\nmax_count_per_task = 3\nmax_minutes_per_day = 90\n\n[limits.sandbox]\nmax_count_per_day = 0\n",
        )
        .unwrap();
        assert_eq!(tuned.limits.ci.max_count_per_task, Some(3));
        assert_eq!(tuned.limits.ci.max_minutes_per_day, Some(90));
        assert_eq!(tuned.limits.ci.max_count_per_day, None);
        assert_eq!(tuned.limits.sandbox.max_count_per_day, Some(0));
        let ci = tuned.budget_limits(crate::budget::BudgetClass::Ci);
        assert_eq!(ci.max_count_per_task, Some(3));
        assert_eq!(ci.max_minutes_per_day, Some(90.0));
        assert_eq!(ci.max_minutes_per_task, None);
        let sandbox = tuned.budget_limits(crate::budget::BudgetClass::Sandbox);
        assert_eq!(sandbox.max_count_per_day, Some(0));
    }

    #[test]
    fn budget_ceilings_survive_a_toml_round_trip_and_unset_ones_are_not_written() {
        let tuned = with_budget("\n[limits.ci]\nmax_count_per_task = 3\n").unwrap();
        let text = tuned.to_toml_string().unwrap();
        assert!(text.contains("[limits.ci]"), "{text}");
        assert!(!text.contains("limits.sandbox"), "{text}");
        let again = AgentIdentity::from_toml_str(&text, "agents/rust-implementer.toml").unwrap();
        assert_eq!(again.limits, tuned.limits);
        let plain = example().to_toml_string().unwrap();
        assert!(!plain.contains("limits.ci") && !plain.contains("limits.sandbox"));
    }

    #[test]
    fn a_budget_ceiling_above_the_host_default_is_refused_naming_the_field() {
        let host = crate::budget::BudgetConfig::default();
        let cases = [
            (
                "ci",
                "max_count_per_task",
                host.ci.max_count_per_task.unwrap() as u64 + 1,
            ),
            (
                "ci",
                "max_count_per_day",
                host.ci.max_count_per_day.unwrap() as u64 + 1,
            ),
            (
                "ci",
                "max_minutes_per_task",
                host.ci.max_minutes_per_task.unwrap() as u64 + 1,
            ),
            (
                "ci",
                "max_minutes_per_day",
                host.ci.max_minutes_per_day.unwrap() as u64 + 1,
            ),
            (
                "sandbox",
                "max_count_per_task",
                host.sandbox.max_count_per_task.unwrap() as u64 + 1,
            ),
            (
                "sandbox",
                "max_minutes_per_day",
                host.sandbox.max_minutes_per_day.unwrap() as u64 + 1,
            ),
        ];
        for (class, key, value) in cases {
            let (field, reason) = invalid_field(with_budget(&format!(
                "\n[limits.{class}]\n{key} = {value}\n"
            )));
            assert_eq!(field, format!("limits.{class}.{key}"));
            assert!(reason.contains("host ceiling"), "{reason}");
        }
        let at_the_ceiling = host.ci.max_count_per_task.unwrap();
        assert!(with_budget(&format!(
            "\n[limits.ci]\nmax_count_per_task = {at_the_ceiling}\n"
        ))
        .is_ok());
        let minutes_ceiling = host.ci.max_minutes_per_day.unwrap() as u64;
        assert!(with_budget(&format!(
            "\n[limits.ci]\nmax_minutes_per_day = {minutes_ceiling}\nmax_minutes_per_task = {}\nmax_count_per_day = {}\n",
            host.ci.max_minutes_per_task.unwrap() as u64,
            host.ci.max_count_per_day.unwrap()
        ))
        .is_ok());
    }

    #[test]
    fn an_unknown_budget_key_is_a_parse_error() {
        let err = with_budget("\n[limits.ci]\nmax_everything = 1\n").unwrap_err();
        assert!(matches!(err, IdentityError::Parse { .. }), "{err:?}");
        let err = with_budget("\n[limits.deploy]\nmax_count_per_task = 1\n").unwrap_err();
        assert!(matches!(err, IdentityError::Parse { .. }), "{err:?}");
    }
}
