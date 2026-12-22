use super::oracle::parse_check;
use super::parse::{count_lines, Hunk, HunkId, MarkedFile, Side};
use super::syntax::{definitions, outline, rows, syntax_errors, Item, Language};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use tree_sitter::{Node, Tree};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    IdenticalSides,
    OneSideUnchanged,
    WhitespaceOnly,
    IndependentAdditions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreResolution {
    pub id: HunkId,
    pub rule: Rule,
    pub text: String,
}

pub fn pre_resolve(file: &MarkedFile) -> Vec<PreResolution> {
    let language = Language::from_path(&file.path);
    let disjoint = additions_are_disjoint(language, file);
    let mut found: Vec<PreResolution> = file
        .hunks()
        .filter_map(|hunk| {
            let (rule, text) = trivial(hunk)
                .or_else(|| whitespace(language, file, hunk))
                .or_else(|| {
                    disjoint
                        .then(|| independent(language, file, hunk))
                        .flatten()
                })?;
            Some(PreResolution {
                id: hunk.id.clone(),
                rule,
                text,
            })
        })
        .collect();
    let unsafe_together = joined_file_has_new_problems(language, file, &found);
    found.retain(|found| !(unsafe_together && found.rule == Rule::IndependentAdditions));
    found
}

fn trivial(hunk: &Hunk) -> Option<(Rule, String)> {
    if hunk.ours == hunk.theirs {
        return Some((Rule::IdenticalSides, hunk.ours.clone()));
    }
    let base = hunk.base.as_ref()?;
    if base == &hunk.ours {
        Some((Rule::OneSideUnchanged, hunk.theirs.clone()))
    } else if base == &hunk.theirs {
        Some((Rule::OneSideUnchanged, hunk.ours.clone()))
    } else {
        None
    }
}

fn without_trailing_space(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect()
}

fn whitespace(language: Language, file: &MarkedFile, hunk: &Hunk) -> Option<(Rule, String)> {
    if matches!(
        language,
        Language::Text | Language::Markdown | Language::Yaml
    ) {
        return None;
    }
    let ours = without_trailing_space(&hunk.ours);
    let theirs = without_trailing_space(&hunk.theirs);
    let base = hunk.base.as_deref().map(without_trailing_space)?;
    let text = if ours == theirs || theirs == base {
        &hunk.ours
    } else if ours == base {
        &hunk.theirs
    } else {
        return None;
    };
    for side in [Side::Ours, Side::Base, Side::Theirs] {
        let source = file.compose(side)?;
        let lines = file.side_lines(&hunk.id, side)?;
        if touches_multiline_text(language, &source, lines) {
            return None;
        }
    }
    Some((Rule::WhitespaceOnly, text.clone()))
}

fn touches_multiline_text(language: Language, source: &str, lines: Range<usize>) -> bool {
    let tree = language.parse(source);
    let Some(tree) = tree.filter(|tree| !tree.root_node().has_error()) else {
        return true;
    };
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let span = rows(node);
        if span.end <= lines.start || span.start >= lines.end {
            continue;
        }
        if node.kind().contains("string") && span.len() > 1 {
            return true;
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    false
}

type Names = BTreeMap<(String, String), isize>;

fn names(language: Language, source: &str) -> Names {
    let mut counts = Names::new();
    for definition in definitions(language, source) {
        *counts
            .entry((definition.kind, definition.path))
            .or_default() += 1;
    }
    counts
}

fn additions_are_disjoint(language: Language, file: &MarkedFile) -> bool {
    let [Some(base), Some(ours), Some(theirs)] =
        [Side::Base, Side::Ours, Side::Theirs].map(|side| file.compose(side))
    else {
        return false;
    };
    let base = names(language, &base);
    let added = |source: &str| -> HashSet<String> {
        names(language, source)
            .into_iter()
            .filter(|(key, count)| *count > base.get(key).copied().unwrap_or(0))
            .map(|((_, path), _)| path)
            .collect()
    };
    added(&ours).is_disjoint(&added(&theirs))
}

fn independent(language: Language, file: &MarkedFile, hunk: &Hunk) -> Option<(Rule, String)> {
    let base_is_empty = hunk
        .base
        .as_deref()
        .is_some_and(|base| base.trim().is_empty());
    if language == Language::Text
        || !base_is_empty
        || hunk.ours.trim().is_empty()
        || hunk.theirs.trim().is_empty()
        || (language == Language::Yaml
            && [&hunk.ours, &hunk.theirs]
                .iter()
                .any(|side| side.contains(['&', '*'])))
    {
        return None;
    }
    let ours = &hunk.ours;
    let joined = format!("{ours}{}", hunk.theirs);
    let variant = |text: &str| {
        file.render(|other| {
            Some(if other.id == hunk.id {
                text.to_string()
            } else {
                other.ours.clone()
            })
        })
    };
    let combined = variant(&joined);
    if !syntax_errors(language, &combined)?.is_empty() {
        return None;
    }
    let (with_ours, with_theirs) = (variant(&hunk.ours), variant(&hunk.theirs));
    if !parse_check(language, Some(&with_ours), Some(&with_theirs), &combined).is_clean() {
        return None;
    }
    let mut expected = names(language, &with_ours);
    for (key, count) in names(language, &with_theirs) {
        *expected.entry(key).or_default() += count;
    }
    for (key, count) in names(language, &variant("")) {
        *expected.entry(key).or_default() -= count;
    }
    expected.retain(|_, count| *count != 0);
    if names(language, &combined) != expected {
        return None;
    }
    let present = names(language, &combined);
    let occurrences = |path: &str| -> isize {
        present
            .iter()
            .filter(|((_, other), _)| other == path)
            .map(|(_, count)| count)
            .sum()
    };
    let unchanged = names(language, &variant(""));
    let reused = present.iter().any(|(key, count)| {
        *count > unchanged.get(key).copied().unwrap_or(0) && occurrences(&key.1) > 1
    });
    if reused {
        return None;
    }
    let start = file.side_lines(&hunk.id, Side::Ours)?.start;
    let middle = start + count_lines(ours);
    let end = middle + count_lines(&hunk.theirs);
    siblings(language, &combined, [start..middle, middle..end])
        .then_some((Rule::IndependentAdditions, joined))
}

fn trim_blank(source: &[&str], mut lines: Range<usize>) -> Range<usize> {
    let blank = |index: usize| source.get(index).is_none_or(|line| line.trim().is_empty());
    while lines.start < lines.end && blank(lines.start) {
        lines.start += 1;
    }
    while lines.end > lines.start && blank(lines.end - 1) {
        lines.end -= 1;
    }
    lines
}

fn movable(language: Language, node: Node<'_>, items: &[Item], source: &str) -> bool {
    if !items
        .iter()
        .any(|item| item.unique && item.node == node.id())
    {
        return false;
    }
    let text = source.get(node.byte_range()).unwrap_or_default();
    if text.starts_with('@') {
        return false;
    }
    let declared = if node.kind() == "export_statement" {
        node.child_by_field_name("declaration")
            .filter(|_| !text.starts_with("export default"))
    } else {
        Some(node)
    };
    let Some(kind) = declared.map(|declared| declared.kind()) else {
        return false;
    };
    match language {
        Language::Rust => match kind {
            "use_declaration" => !text.contains('*'),
            _ => matches!(
                kind,
                "function_item"
                    | "struct_item"
                    | "enum_item"
                    | "union_item"
                    | "trait_item"
                    | "mod_item"
                    | "const_item"
                    | "static_item"
                    | "type_item"
            ),
        },
        Language::Python => matches!(kind, "function_definition" | "class_definition"),
        Language::TypeScript | Language::Tsx | Language::JavaScript => matches!(
            kind,
            "function_declaration"
                | "generator_function_declaration"
                | "class_declaration"
                | "interface_declaration"
                | "type_alias_declaration"
                | "enum_declaration"
        ),
        Language::Go => matches!(
            kind,
            "function_declaration" | "method_declaration" | "type_declaration"
        ),
        Language::Toml => matches!(kind, "pair" | "table"),
        Language::Json => kind == "pair",
        Language::Yaml => kind == "block_mapping_pair",
        Language::Markdown | Language::Text => kind == "section",
    }
}

fn siblings(language: Language, source: &str, segments: [Range<usize>; 2]) -> bool {
    language
        .parse(source)
        .is_some_and(|tree| siblings_in(language, &tree, source, segments))
}

fn siblings_in(language: Language, tree: &Tree, source: &str, segments: [Range<usize>; 2]) -> bool {
    let items = outline(language, tree, source);
    let lines: Vec<&str> = source.lines().collect();
    let mut parents = HashSet::new();
    for segment in segments {
        let segment = trim_blank(&lines, segment);
        let mut found = Vec::new();
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            let span = trim_blank(&lines, rows(node));
            if span.end <= segment.start || span.start >= segment.end {
                continue;
            }
            let inside = span.start >= segment.start && span.end <= segment.end;
            let wrapper = node == tree.root_node()
                || matches!(
                    node.kind(),
                    "block" | "block_node" | "block_mapping" | "document"
                );
            if inside && !wrapper {
                found.push(node);
                continue;
            }
            let covers = span.start <= segment.start && span.end >= segment.end;
            if !inside && !covers {
                return false;
            }
            let mut cursor = node.walk();
            let children: Vec<_> = node.children(&mut cursor).collect();
            pending.extend(children.into_iter().rev());
        }
        let mut definitions = 0;
        let mut attribute_pending = false;
        for node in found {
            match node.kind() {
                "," | "\n" => continue,
                "comment" | "line_comment" | "block_comment" => {}
                "attribute_item" => {
                    let text = source.get(node.byte_range()).unwrap_or_default();
                    if text.contains("macro_use") {
                        return false;
                    }
                    attribute_pending = true;
                }
                _ if movable(language, node, &items, source) => {
                    attribute_pending = false;
                    definitions += 1;
                }
                _ => return false,
            }
            parents.insert(node.parent().map(|parent| parent.id()));
        }
        if definitions == 0 || attribute_pending {
            return false;
        }
    }
    parents.len() == 1
}

fn joined_file_has_new_problems(
    language: Language,
    file: &MarkedFile,
    found: &[PreResolution],
) -> bool {
    if !found
        .iter()
        .any(|resolution| resolution.rule == Rule::IndependentAdditions)
    {
        return false;
    }
    let result = file.render(|hunk| {
        Some(
            found
                .iter()
                .find(|resolution| resolution.id == hunk.id)
                .map_or_else(|| hunk.ours.clone(), |resolution| resolution.text.clone()),
        )
    });
    let ours = file.compose(Side::Ours);
    let theirs = file.compose(Side::Theirs);
    !parse_check(language, ours.as_deref(), theirs.as_deref(), &result).is_clean()
}
