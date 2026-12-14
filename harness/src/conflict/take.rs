use super::oracle::normalise;
use super::parse::{Hunk, MarkedFile, Segment, Side};
use super::syntax::{definitions, Language};
use super::verdict::Take;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

const ANCHOR_LINES: usize = 3;

pub(crate) struct Resolved<'a> {
    pub hunk: &'a Hunk,
    pub taken: Option<Take>,
    lines: Option<Vec<String>>,
}

impl Resolved<'_> {
    fn text(&self) -> Option<&str> {
        match self.taken? {
            Take::Ours => Some(&self.hunk.ours),
            Take::Theirs => Some(&self.hunk.theirs),
        }
    }

    pub fn novel_lines(&self) -> Vec<String> {
        if self.taken.is_some() {
            return Vec::new();
        }
        let known: BTreeSet<&str> = self
            .hunk
            .ours
            .lines()
            .chain(self.hunk.theirs.lines())
            .filter_map(normalise)
            .collect();
        self.lines
            .iter()
            .flatten()
            .filter_map(|line| normalise(line))
            .filter(|line| !known.contains(line))
            .map(str::to_string)
            .collect()
    }
}

struct Anchor<'a> {
    lines: Vec<&'a str>,
    pinned: bool,
}

fn find(haystack: &[&str], needle: &[&str], from: usize) -> Option<usize> {
    let last = haystack.len().checked_sub(needle.len())?;
    (from..=last).find(|&start| haystack[start..start + needle.len()] == *needle)
}

fn anchors(segments: &[Segment], index: usize) -> (Anchor<'_>, Anchor<'_>) {
    let text = |at: Option<usize>| match at.and_then(|at| segments.get(at)) {
        Some(Segment::Text(text)) => text.lines().collect(),
        _ => Vec::new(),
    };
    let before: Vec<&str> = text(index.checked_sub(1));
    let after: Vec<&str> = text(Some(index + 1));
    let starts = index == 0 || (index == 1 && before.len() <= ANCHOR_LINES);
    let ends =
        index + 1 == segments.len() || (index + 2 == segments.len() && after.len() <= ANCHOR_LINES);
    let skip = before.len().saturating_sub(ANCHOR_LINES);
    (
        Anchor {
            lines: before[skip..].to_vec(),
            pinned: starts,
        },
        Anchor {
            lines: after.into_iter().take(ANCHOR_LINES).collect(),
            pinned: ends,
        },
    )
}

type Positions<'a> = HashMap<&'a str, Vec<usize>>;

fn positions<'a>(result: &[&'a str]) -> Positions<'a> {
    let mut found = Positions::new();
    for (index, line) in result.iter().enumerate() {
        found.entry(line).or_default().push(index);
    }
    found
}

fn occurs(
    result: &[&str],
    known: &Positions<'_>,
    before: &Anchor<'_>,
    side: &str,
    after: &Anchor<'_>,
) -> bool {
    let needle: Vec<&str> = before
        .lines
        .iter()
        .copied()
        .chain(side.lines())
        .chain(after.lines.iter().copied())
        .collect();
    let Some(last) = result.len().checked_sub(needle.len()) else {
        return false;
    };
    let first = if after.pinned { last } else { 0 };
    let last = if before.pinned { 0 } else { last };
    needle.first().is_none_or(|head| {
        let starts = known.get(head).map(Vec::as_slice).unwrap_or_default();
        starts[starts.partition_point(|&start| start < first)..]
            .iter()
            .take_while(|&&start| start <= last)
            .any(|&start| result[start..].starts_with(&needle))
    })
}

fn region(
    result: &[&str],
    before: &Anchor<'_>,
    after: &Anchor<'_>,
    cursor: usize,
) -> Option<Range<usize>> {
    let start = if before.pinned {
        result
            .starts_with(&before.lines)
            .then_some(before.lines.len())?
    } else {
        find(result, &before.lines, cursor)? + before.lines.len()
    };
    let end = if after.pinned {
        let end = result.len().checked_sub(after.lines.len())?;
        (result.ends_with(&after.lines) && end >= start).then_some(end)?
    } else {
        find(result, &after.lines, start)?
    };
    Some(start..end)
}

pub(crate) fn locate<'a>(marked: &'a MarkedFile, text: &str) -> Vec<Resolved<'a>> {
    let result: Vec<&str> = text.lines().collect();
    let known = positions(&result);
    let mut cursor = 0;
    let mut found = Vec::new();
    let hunks = marked.segments.iter().enumerate();
    for (index, hunk) in hunks.filter_map(|(index, segment)| match segment {
        Segment::Hunk(hunk) => Some((index, hunk)),
        Segment::Text(_) => None,
    }) {
        let (before, after) = anchors(&marked.segments, index);
        let taken = [(Take::Ours, &hunk.ours), (Take::Theirs, &hunk.theirs)]
            .into_iter()
            .find(|(_, side)| occurs(&result, &known, &before, side, &after))
            .map(|(take, _)| take);
        let lines = region(&result, &before, &after, cursor).map(|range| {
            cursor = range.end;
            result[range].iter().copied().map(str::to_string).collect()
        });
        found.push(Resolved { hunk, taken, lines });
    }
    found
}

pub(crate) fn keeps_fixed_text(marked: &MarkedFile, text: &str) -> bool {
    let result: Vec<&str> = text.lines().collect();
    let last = marked.segments.len().saturating_sub(1);
    let mut cursor = 0;
    marked.segments.iter().enumerate().all(|(index, segment)| {
        let Segment::Text(fixed) = segment else {
            return true;
        };
        let fixed: Vec<&str> = fixed.lines().collect();
        let rest = &result[cursor..];
        let start = if index == 0 {
            rest.starts_with(&fixed).then_some(0)
        } else if index == last {
            rest.ends_with(&fixed).then(|| rest.len() - fixed.len())
        } else {
            find(rest, &fixed, 0)
        };
        cursor += start.map_or(0, |start| start + fixed.len());
        start.is_some()
    })
}

pub(crate) fn taken_text(resolved: &[Resolved<'_>]) -> [String; 4] {
    let mut excluded: [String; 4] = Default::default();
    for entry in resolved {
        let Some(chosen) = entry.text() else {
            continue;
        };
        let sides = [
            entry.hunk.base.as_deref().unwrap_or_default(),
            &entry.hunk.ours,
            &entry.hunk.theirs,
            chosen,
        ];
        for (text, side) in excluded.iter_mut().zip(sides) {
            text.push_str(side);
            if !side.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    excluded
}

pub(crate) fn taken_definitions(
    language: Language,
    marked: &MarkedFile,
    resolved: &[Resolved<'_>],
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for side in [Side::Base, Side::Ours, Side::Theirs] {
        let ranges: Vec<Range<usize>> = resolved
            .iter()
            .filter(|entry| entry.taken.is_some())
            .filter_map(|entry| marked.side_lines(&entry.hunk.id, side))
            .collect();
        if ranges.is_empty() {
            continue;
        }
        let Some(source) = marked.compose(side) else {
            continue;
        };
        found.extend(
            definitions(language, &source)
                .into_iter()
                .filter(|definition| {
                    ranges
                        .iter()
                        .any(|range| range.contains(&(definition.line - 1)))
                })
                .map(|definition| definition.path),
        );
    }
    found
}
