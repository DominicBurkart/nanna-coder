use glob::Pattern;
use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SelectorError {
    #[error("`{pattern}` in {field} is not a valid subagent pattern: {reason}")]
    InvalidPattern {
        field: &'static str,
        pattern: String,
        reason: String,
    },
    #[error("`{pattern}` in {field} matches no subagent in the identity catalog")]
    MatchesNothing {
        field: &'static str,
        pattern: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentPattern {
    source: String,
    pattern: Pattern,
}

impl SubagentPattern {
    pub fn parse(field: &'static str, source: &str) -> Result<Self, SelectorError> {
        let invalid = |reason: &str| SelectorError::InvalidPattern {
            field,
            pattern: source.to_string(),
            reason: reason.to_string(),
        };
        if source.is_empty() {
            return Err(invalid("the pattern is empty"));
        }
        if !source
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '*' | '?'))
        {
            return Err(invalid(
                "only letters, digits, `-`, `_`, `.`, `*` and `?` are allowed",
            ));
        }
        let pattern = Pattern::new(source).map_err(|e| invalid(&e.to_string()))?;
        Ok(Self {
            source: source.to_string(),
            pattern,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.source
    }

    pub fn matches(&self, subagent: &str) -> bool {
        self.pattern.matches(subagent)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectorSpec {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Which subagents a hook applies to: all of them, narrowed by an optional
/// allowlist and an optional denylist. A subagent is selected when the
/// allowlist is empty or names it, and the denylist does not. Deny wins.
///
/// ```
/// use harness::hooks::Selector;
///
/// assert!(Selector::all().selects("rust-implementer"));
/// let only = Selector::new(&["rust-*"], &[] as &[&str]).unwrap();
/// assert!(only.selects("rust-implementer"));
/// assert!(!only.selects("reviewer"));
/// let except = Selector::new(&[] as &[&str], &["reviewer"]).unwrap();
/// assert!(except.selects("rust-implementer"));
/// assert!(!except.selects("reviewer"));
/// let both = Selector::new(&["rust-*"], &["rust-implementer"]).unwrap();
/// assert!(!both.selects("rust-implementer"));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selector {
    allow: Vec<SubagentPattern>,
    deny: Vec<SubagentPattern>,
}

impl Selector {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn new<A: AsRef<str>, D: AsRef<str>>(
        allow: &[A],
        deny: &[D],
    ) -> Result<Self, SelectorError> {
        let parse = |field: &'static str, items: Vec<&str>| {
            items
                .into_iter()
                .map(|item| SubagentPattern::parse(field, item))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            allow: parse("allow", allow.iter().map(AsRef::as_ref).collect())?,
            deny: parse("deny", deny.iter().map(AsRef::as_ref).collect())?,
        })
    }

    pub fn from_spec(spec: &SelectorSpec) -> Result<Self, SelectorError> {
        Self::new(&spec.allow, &spec.deny)
    }

    pub fn selects(&self, subagent: &str) -> bool {
        let allowed = self.allow.is_empty() || self.allow.iter().any(|p| p.matches(subagent));
        allowed && !self.deny.iter().any(|p| p.matches(subagent))
    }

    pub fn is_unrestricted(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty()
    }

    pub fn validate_against<S: AsRef<str>>(&self, catalog: &[S]) -> Result<(), SelectorError> {
        let check = |field: &'static str, patterns: &[SubagentPattern]| {
            patterns
                .iter()
                .find(|p| !catalog.iter().any(|name| p.matches(name.as_ref())))
                .map_or(Ok(()), |p| {
                    Err(SelectorError::MatchesNothing {
                        field,
                        pattern: p.as_str().to_string(),
                    })
                })
        };
        check("allow", &self.allow)?;
        check("deny", &self.deny)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const NONE: [&str; 0] = [];

    #[test]
    fn the_default_selector_selects_every_subagent() {
        for name in ["rust-implementer", "unscoped", "x"] {
            assert!(Selector::all().selects(name));
        }
        assert!(Selector::all().is_unrestricted());
    }

    #[test]
    fn an_allowlist_narrows_to_matching_names() {
        let selector = Selector::new(&["rust-*", "docs-writer"], &NONE).unwrap();
        assert!(selector.selects("rust-implementer"));
        assert!(selector.selects("docs-writer"));
        assert!(!selector.selects("reviewer"));
        assert!(!selector.is_unrestricted());
    }

    #[test]
    fn a_denylist_removes_matching_names() {
        let selector = Selector::new(&NONE, &["pr-*"]).unwrap();
        assert!(!selector.selects("pr-shepherd"));
        assert!(selector.selects("reviewer"));
    }

    #[test]
    fn deny_beats_allow() {
        let selector = Selector::new(&["*"], &["auditor"]).unwrap();
        assert!(!selector.selects("auditor"));
        assert!(selector.selects("reviewer"));
    }

    #[test]
    fn question_mark_matches_exactly_one_character() {
        let selector = Selector::new(&["a?c"], &NONE).unwrap();
        assert!(selector.selects("abc"));
        assert!(!selector.selects("ac"));
        assert!(!selector.selects("abbc"));
    }

    #[test]
    fn matching_is_case_sensitive_and_anchored() {
        let selector = Selector::new(&["rust"], &NONE).unwrap();
        assert!(!selector.selects("Rust"));
        assert!(!selector.selects("rust-implementer"));
    }

    #[test]
    fn malformed_patterns_are_rejected_with_their_field() {
        for bad in ["", "a b", "a/b", "[x]", "a\u{0}", "é", "{a,b}", "a!"] {
            let err = Selector::new(&[bad], &NONE).unwrap_err();
            assert!(
                matches!(err, SelectorError::InvalidPattern { field: "allow", .. }),
                "{bad:?}: {err:?}"
            );
            let err = Selector::new(&NONE, &[bad]).unwrap_err();
            assert!(
                matches!(err, SelectorError::InvalidPattern { field: "deny", .. }),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn catalog_validation_rejects_patterns_that_match_nothing() {
        let catalog = ["rust-implementer", "reviewer"];
        assert!(Selector::new(&["rust-*"], &["reviewer"])
            .unwrap()
            .validate_against(&catalog)
            .is_ok());
        let typo = Selector::new(&["rust-implmenter"], &NONE).unwrap();
        assert_eq!(
            typo.validate_against(&catalog),
            Err(SelectorError::MatchesNothing {
                field: "allow",
                pattern: "rust-implmenter".into()
            })
        );
        let deny_typo = Selector::new(&NONE, &["reviwer"]).unwrap();
        assert_eq!(
            deny_typo.validate_against(&catalog),
            Err(SelectorError::MatchesNothing {
                field: "deny",
                pattern: "reviwer".into()
            })
        );
        assert!(Selector::all().validate_against(&catalog).is_ok());
    }

    #[test]
    fn spec_with_unknown_keys_is_refused() {
        let err = toml::from_str::<SelectorSpec>("allow = []\nbogus = 1").unwrap_err();
        assert!(err.to_string().contains("bogus"));
    }

    fn name() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9_-]{0,12}"
    }

    fn name_or_star() -> impl Strategy<Value = String> {
        prop_oneof![name(), "[a-z]{1,3}\\*", Just("*".to_string())]
    }

    proptest! {
        #[test]
        fn a_denied_name_is_never_selected(
            name in name(),
            allow in proptest::collection::vec(name_or_star(), 0..4),
        ) {
            let selector = Selector::new(&allow, std::slice::from_ref(&name)).unwrap();
            prop_assert!(!selector.selects(&name));
        }

        #[test]
        fn an_empty_allowlist_selects_everything_not_denied(
            name in name(),
            deny in proptest::collection::vec(name_or_star(), 0..4),
        ) {
            let selector = Selector::new(&NONE, &deny).unwrap();
            let denied = deny.iter().any(|d| Pattern::new(d).unwrap().matches(&name));
            prop_assert_eq!(selector.selects(&name), !denied);
        }

        #[test]
        fn adding_a_deny_never_widens_the_selection(
            name in name(),
            allow in proptest::collection::vec(name_or_star(), 0..4),
            deny in name_or_star(),
        ) {
            let before = Selector::new(&allow, &NONE).unwrap();
            let after = Selector::new(&allow, &[deny]).unwrap();
            prop_assert!(!after.selects(&name) || before.selects(&name));
        }

        #[test]
        fn an_allowlist_selects_the_union_of_its_patterns(
            name in name(),
            first in name_or_star(),
            extra in name_or_star(),
        ) {
            let narrow = Selector::new(std::slice::from_ref(&first), &NONE).unwrap();
            let wide = Selector::new(&[first, extra.clone()], &NONE).unwrap();
            let extra_matches = Pattern::new(&extra).unwrap().matches(&name);
            prop_assert_eq!(wide.selects(&name), narrow.selects(&name) || extra_matches);
        }
    }
}
