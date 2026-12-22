use super::merge::{ConflictKind, Operation};
use super::parse::HunkId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const VERDICT_VERSION: u32 = 1;
pub const MAX_FINDINGS: usize = 20;
pub const MAX_REASON_CHARS: usize = 200;
pub const MAX_CHANGES: usize = 100;
pub const MAX_CHANGE_LINES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Resolver,
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Take {
    Ours,
    Theirs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkChange {
    pub path: String,
    pub id: HunkId,
    pub taken: Option<Take>,
    pub dropped: Vec<String>,
    pub added: Vec<String>,
    pub omitted_lines: usize,
}

impl HunkChange {
    pub(crate) fn new(
        path: &str,
        id: HunkId,
        taken: Option<Take>,
        dropped: Vec<String>,
        added: Vec<String>,
    ) -> Self {
        let mut omitted_lines = 0;
        let mut limit = |lines: Vec<String>| -> Vec<String> {
            omitted_lines += lines.len().saturating_sub(MAX_CHANGE_LINES);
            lines
                .iter()
                .take(MAX_CHANGE_LINES)
                .map(|line| bounded(line))
                .collect()
        };
        let (dropped, added) = (limit(dropped), limit(added));
        Self {
            path: path.to_string(),
            id,
            taken,
            dropped,
            added,
            omitted_lines,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Unresolved,
    Parse,
    Preservation,
    Scope,
    Oracles,
}

impl Level {
    pub fn number(self) -> u8 {
        self as u8 + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pass,
    Fail,
    NotRun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub path: String,
    pub hunks: Vec<HunkId>,
    pub line: Option<usize>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelReport {
    pub level: Level,
    pub status: Status,
    pub blocking: bool,
    pub hunks: Vec<HunkId>,
    pub findings: Vec<Finding>,
    pub omitted_findings: usize,
    pub changes: Vec<HunkChange>,
    pub omitted_changes: usize,
    pub reason: Option<String>,
}

fn bounded(text: &str) -> String {
    let mut chars = text.chars();
    let mut short: String = chars.by_ref().take(MAX_REASON_CHARS).collect();
    if chars.next().is_some() {
        short.pop();
        short.push('\u{2026}');
    }
    short
}

#[derive(Default)]
pub(crate) struct Collector {
    findings: Vec<Finding>,
    omitted: usize,
    hunks: BTreeSet<HunkId>,
    unchecked: Vec<String>,
    ordered: Vec<HunkId>,
    changes: Vec<HunkChange>,
    omitted_changes: usize,
}

impl Collector {
    fn flag(&mut self, hunks: &[HunkId]) {
        for id in hunks {
            if !self.hunks.contains(id) {
                self.hunks.insert(id.clone());
                self.ordered.push(id.clone());
            }
        }
    }

    pub fn is_full(&self) -> bool {
        self.findings.len() >= MAX_FINDINGS
    }

    pub fn find(&mut self, path: &str, hunks: &[HunkId], line: Option<usize>, reason: &str) {
        self.find_each(path, hunks, &[line], reason);
    }

    pub fn find_each(
        &mut self,
        path: &str,
        hunks: &[HunkId],
        lines: &[Option<usize>],
        reason: &str,
    ) {
        self.flag(if lines.is_empty() { &[] } else { hunks });
        let room = MAX_FINDINGS.saturating_sub(self.findings.len());
        self.omitted += lines.len().saturating_sub(room);
        self.findings
            .extend(lines.iter().take(room).map(|&line| Finding {
                path: path.to_string(),
                hunks: hunks.to_vec(),
                line,
                reason: bounded(reason),
            }));
    }

    pub fn change(&mut self, change: HunkChange) {
        if self.changes.len() < MAX_CHANGES {
            self.changes.push(change);
        } else {
            self.omitted_changes += 1;
        }
    }

    pub fn unchecked(&mut self, path: &str, hunks: &[HunkId]) {
        self.flag(hunks);
        self.unchecked.push(path.to_string());
    }

    pub fn finish(self, level: Level, nothing_to_check: bool) -> LevelReport {
        let (status, reason) = if !self.findings.is_empty() {
            (Status::Fail, None)
        } else if !self.unchecked.is_empty() {
            let reason = format!(
                "{} conflicted file(s) not checked: {}",
                self.unchecked.len(),
                self.unchecked.join(", ")
            );
            (Status::NotRun, Some(bounded(&reason)))
        } else if nothing_to_check {
            (Status::NotRun, Some("no conflicted files".to_string()))
        } else {
            (Status::Pass, None)
        };
        LevelReport {
            level,
            status,
            blocking: false,
            hunks: self.ordered,
            findings: self.findings,
            omitted_findings: self.omitted,
            changes: self.changes,
            omitted_changes: self.omitted_changes,
            reason,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictSummary {
    pub path: String,
    pub kind: ConflictKind,
    pub hunks: Vec<HunkId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultKind {
    WorkTree,
    Commit(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub version: u32,
    pub operation: Operation,
    pub ours: String,
    pub theirs: String,
    pub base: Option<String>,
    pub result: ResultKind,
    pub origin: Origin,
    pub conflicts: Vec<ConflictSummary>,
    pub levels: Vec<LevelReport>,
    pub highest_level_run: Option<u8>,
    pub blocked: bool,
    pub flags: usize,
    pub summary: String,
}

impl Verdict {
    pub fn level(&self, level: Level) -> &LevelReport {
        self.levels
            .iter()
            .find(|report| report.level == level)
            .expect("every verdict reports every level")
    }
}

pub(crate) fn blocked(levels: &[LevelReport]) -> bool {
    levels
        .iter()
        .any(|report| report.blocking && report.status == Status::Fail)
}

pub(crate) fn flags(levels: &[LevelReport]) -> usize {
    levels
        .iter()
        .filter(|report| !report.blocking && report.status == Status::Fail)
        .map(|report| report.findings.len() + report.omitted_findings)
        .sum()
}

fn ranges(numbers: &[u8]) -> String {
    let mut found: Vec<(u8, u8)> = Vec::new();
    for &number in numbers {
        match found.last_mut() {
            Some((_, end)) if *end + 1 == number => *end = number,
            _ => found.push((number, number)),
        }
    }
    found
        .iter()
        .map(|&(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn summarise(levels: &[LevelReport], highest: Option<u8>) -> String {
    let numbers = |wanted: &dyn Fn(&LevelReport) -> bool| -> Vec<u8> {
        levels
            .iter()
            .filter(|report| wanted(report))
            .map(|report| report.level.number())
            .collect()
    };
    let named = |found: &[u8]| {
        let noun = if found.len() == 1 { "level" } else { "levels" };
        format!("{noun} {}", ranges(found))
    };
    let failed = numbers(&|report| report.blocking && report.status == Status::Fail);
    let passed = numbers(&|report| report.status == Status::Pass);
    let headline = if !failed.is_empty() {
        format!("blocked at {}", named(&failed))
    } else if !passed.is_empty() {
        format!("no problem found at {}", named(&passed))
    } else {
        "no level passed".to_string()
    };
    let not_run = numbers(&|report| report.status == Status::NotRun);
    format!(
        "{headline}; {} flags; not run: {}; highest level run: {}",
        flags(levels),
        ranges(&not_run),
        highest.map_or_else(|| "none".to_string(), |level| level.to_string())
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_summary_of_nothing_claims_nothing() {
        assert_eq!(
            super::summarise(&[], None),
            "no level passed; 0 flags; not run: ; highest level run: none"
        );
    }
}
