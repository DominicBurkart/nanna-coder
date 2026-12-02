use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_PROBE_ROWS: usize = 32;
pub const MAX_FINDINGS: usize = 40;
pub const MAX_PATH_CHARS: usize = 160;
pub const MAX_CODE_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub sha256: String,
    pub size: u64,
    pub ranges: Vec<ByteRange>,
    pub chunk_errors: u32,
}

impl Coverage {
    pub fn complete_for(&self, sha256: &str, size: u64) -> bool {
        if self.sha256 != sha256 || self.size != size || self.chunk_errors != 0 {
            return false;
        }
        let Some(first) = self.ranges.first() else {
            return false;
        };
        if first.start != 0 {
            return false;
        }
        let mut reached = 0u64;
        let mut previous: Option<&ByteRange> = None;
        for range in &self.ranges {
            if range.start >= range.end || range.end > size {
                return false;
            }
            if let Some(before) = previous {
                if range.start <= before.start || range.start > reached || range.end <= before.end {
                    return false;
                }
            }
            reached = range.end;
            previous = Some(range);
        }
        reached == size
    }

    pub fn has_overlaps(&self) -> bool {
        self.ranges
            .windows(2)
            .any(|pair| pair[1].start < pair[0].end)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOutcome {
    Pass,
    Flag,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRow {
    pub probe: String,
    pub outcome: ProbeOutcome,
    pub findings: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingRow {
    pub probe: String,
    pub code: String,
    pub path: Option<String>,
    pub line: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUse {
    pub prompt: u64,
    pub completion: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditSummary {
    pub started_at: DateTime<Utc>,
    pub wall_ms: u64,
    pub model: String,
    pub tokens: TokenUse,
    pub chunks: u32,
    pub probes: Vec<ProbeRow>,
    pub findings: Vec<FindingRow>,
    pub escalation_reason: Option<String>,
}

pub fn bounded(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: u64, end: u64) -> ByteRange {
        ByteRange { start, end }
    }

    fn coverage(ranges: Vec<ByteRange>) -> Coverage {
        Coverage {
            sha256: "h".into(),
            size: 100,
            ranges,
            chunk_errors: 0,
        }
    }

    #[test]
    fn contiguous_ranges_over_the_whole_artifact_are_complete() {
        assert!(coverage(vec![range(0, 100)]).complete_for("h", 100));
        assert!(coverage(vec![range(0, 40), range(40, 100)]).complete_for("h", 100));
        assert!(!coverage(vec![range(0, 40), range(40, 100)]).has_overlaps());
    }

    #[test]
    fn recorded_overlaps_still_cover_the_artifact() {
        let overlapping = coverage(vec![range(0, 60), range(50, 100)]);
        assert!(overlapping.complete_for("h", 100));
        assert!(overlapping.has_overlaps());
    }

    #[test]
    fn any_gap_or_misbinding_is_incomplete() {
        let gap = coverage(vec![range(0, 40), range(41, 100)]);
        assert!(!gap.complete_for("h", 100));
        assert!(!coverage(vec![range(1, 100)]).complete_for("h", 100));
        assert!(!coverage(vec![range(0, 99)]).complete_for("h", 100));
        assert!(!coverage(vec![range(0, 101)]).complete_for("h", 100));
        assert!(!coverage(vec![]).complete_for("h", 100));
        assert!(!coverage(vec![range(0, 100)]).complete_for("other", 100));
        assert!(!coverage(vec![range(0, 100)]).complete_for("h", 99));
        let mut errored = coverage(vec![range(0, 100)]);
        errored.chunk_errors = 1;
        assert!(!errored.complete_for("h", 100));
    }

    #[test]
    fn empty_backwards_repeated_or_shrinking_ranges_are_incomplete() {
        assert!(!coverage(vec![range(0, 0), range(0, 100)]).complete_for("h", 100));
        assert!(!coverage(vec![range(0, 60), range(60, 50), range(50, 100)]).complete_for("h", 100));
        assert!(!coverage(vec![range(0, 60), range(0, 100)]).complete_for("h", 100));
        assert!(!coverage(vec![range(0, 60), range(10, 50), range(50, 100)]).complete_for("h", 100));
    }

    #[test]
    fn bounded_text_drops_control_characters_and_cuts() {
        assert_eq!(bounded("a\nb\u{7}cdef", 4), "abcd");
    }
}
