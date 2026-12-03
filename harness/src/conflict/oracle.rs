use super::syntax::{definitions, faults, Definition, Language, SyntaxError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseCheck {
    pub checked: bool,
    pub new_errors: Vec<SyntaxError>,
    pub duplicates: Vec<Definition>,
}

impl ParseCheck {
    pub fn is_clean(&self) -> bool {
        self.new_errors.is_empty() && self.duplicates.is_empty()
    }
}

fn fault_counts(language: Language, source: &str) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for fault in faults(language, source).unwrap_or_default() {
        *counts.entry(fault.fingerprint).or_default() += 1;
    }
    counts
}

fn definition_counts(language: Language, source: &str) -> HashMap<(String, String), usize> {
    let mut counts = HashMap::new();
    for definition in definitions(language, source) {
        *counts
            .entry((definition.kind, definition.path))
            .or_default() += 1;
    }
    counts
}

fn strict_error(language: Language, source: &str) -> Option<SyntaxError> {
    match language {
        Language::Json => serde_json::from_str::<serde::de::IgnoredAny>(source)
            .err()
            .map(|error| SyntaxError {
                line: error.line(),
                detail: error.to_string(),
            }),
        Language::Toml => toml::from_str::<toml::Table>(source).err().map(|error| {
            let offset = error.span().map_or(0, |span| span.start);
            let before = source.as_bytes().get(..offset).unwrap_or_default();
            SyntaxError {
                line: before.iter().filter(|byte| **byte == b'\n').count() + 1,
                detail: error.message().to_string(),
            }
        }),
        _ => None,
    }
}

pub fn parse_check(
    language: Language,
    ours: Option<&str>,
    theirs: Option<&str>,
    result: &str,
) -> ParseCheck {
    let Some(found) = faults(language, result) else {
        return ParseCheck::default();
    };
    let sides: Vec<&str> = [ours, theirs].into_iter().flatten().collect();
    let allowed: Vec<_> = sides
        .iter()
        .map(|side| fault_counts(language, side))
        .collect();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut new_errors = Vec::new();
    for fault in found {
        let count = seen.entry(fault.fingerprint.clone()).or_default();
        *count += 1;
        let limit = allowed
            .iter()
            .filter_map(|side| side.get(&fault.fingerprint))
            .max()
            .copied()
            .unwrap_or(0);
        if *count > limit {
            new_errors.push(fault.error);
        }
    }
    if new_errors.is_empty()
        && !sides.is_empty()
        && sides
            .iter()
            .all(|side| strict_error(language, side).is_none())
    {
        new_errors.extend(strict_error(language, result));
    }
    let allowed: Vec<_> = sides
        .iter()
        .map(|side| definition_counts(language, side))
        .collect();
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    let mut duplicates = Vec::new();
    for definition in definitions(language, result) {
        let key = (definition.kind.clone(), definition.path.clone());
        let count = seen.entry(key.clone()).or_default();
        *count += 1;
        let limit = allowed
            .iter()
            .filter_map(|side| side.get(&key))
            .max()
            .copied()
            .unwrap_or(0);
        if *count > 1 && *count > limit {
            duplicates.push(definition);
        }
    }
    ParseCheck {
        checked: true,
        new_errors,
        duplicates,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Contributor {
    Ours,
    Theirs,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LostChange {
    AddedDefinition,
    RemovedDefinition,
    KeptDefinition,
    AddedLine,
    RemovedLine,
    KeptLine,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    pub side: Contributor,
    pub change: LostChange,
    pub text: String,
}

type Counts = BTreeMap<String, usize>;

pub(crate) fn normalise(line: &str) -> Option<&str> {
    let line = line.trim().trim_end_matches(',').trim_end();
    line.chars().any(char::is_alphanumeric).then_some(line)
}

fn line_counts(source: &str) -> Counts {
    let mut counts = Counts::new();
    for line in source.lines().filter_map(normalise) {
        *counts.entry(line.to_string()).or_default() += 1;
    }
    counts
}

fn name_counts(language: Language, source: &str) -> Counts {
    let mut counts = Counts::new();
    for definition in definitions(language, source) {
        *counts.entry(definition.path).or_default() += 1;
    }
    counts
}

fn compare(
    [base, ours, theirs, result]: [Counts; 4],
    [added, removed, kept]: [LostChange; 3],
    dropped: &mut Vec<Dropped>,
) {
    let mut keys: Vec<&String> = [&base, &ours, &theirs, &result]
        .into_iter()
        .flat_map(Counts::keys)
        .collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        let [b, o, t, r] =
            [&base, &ours, &theirs, &result].map(|counts| counts.get(key).copied().unwrap_or(0));
        let (added_ours, added_theirs) = (o.saturating_sub(b), t.saturating_sub(b));
        let surviving = o.min(t).min(b);
        let mut report = |side, change| {
            dropped.push(Dropped {
                side,
                change,
                text: key.clone(),
            });
        };
        if r < surviving {
            report(Contributor::Both, kept);
        }
        let present = r.saturating_sub(surviving);
        match (added_ours > present, added_theirs > present) {
            (true, true) => report(Contributor::Both, added),
            (true, false) => report(Contributor::Ours, added),
            (false, true) => report(Contributor::Theirs, added),
            (false, false) => {}
        }
        let back_for_ours = o < b && r > o + added_theirs;
        let back_for_theirs = t < b && r > t + added_ours;
        match (back_for_ours, back_for_theirs) {
            (true, true) => report(Contributor::Both, removed),
            (true, false) => report(Contributor::Ours, removed),
            (false, true) => report(Contributor::Theirs, removed),
            (false, false) => {}
        }
    }
}

pub fn preservation_check(
    language: Language,
    base: Option<&str>,
    ours: &str,
    theirs: &str,
    result: &str,
) -> Vec<Dropped> {
    preservation_outside(language, base, ours, theirs, result, Default::default())
}

pub(crate) fn preservation_outside(
    language: Language,
    base: Option<&str>,
    ours: &str,
    theirs: &str,
    result: &str,
    excluded: [String; 4],
) -> Vec<Dropped> {
    let sources = [base.unwrap_or_default(), ours, theirs, result];
    let mut dropped = Vec::new();
    compare(
        sources.map(|source| name_counts(language, source)),
        [
            LostChange::AddedDefinition,
            LostChange::RemovedDefinition,
            LostChange::KeptDefinition,
        ],
        &mut dropped,
    );
    let mut lines = sources.map(line_counts);
    for (counts, text) in lines.iter_mut().zip(excluded) {
        for (line, taken) in line_counts(&text) {
            if let Some(count) = counts.get_mut(&line) {
                *count = count.saturating_sub(taken);
            }
        }
    }
    compare(
        lines,
        [
            LostChange::AddedLine,
            LostChange::RemovedLine,
            LostChange::KeptLine,
        ],
        &mut dropped,
    );
    let squashed = squash(result);
    dropped.retain(|lost| {
        let reflowed = matches!(lost.change, LostChange::AddedLine | LostChange::KeptLine) && {
            let line = squash(&lost.text);
            line.len() >= MIN_REFLOWED && squashed.contains(&line)
        };
        !reflowed
    });
    dropped
}

const MIN_REFLOWED: usize = 16;

fn squash(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && *ch != ',')
        .collect()
}
