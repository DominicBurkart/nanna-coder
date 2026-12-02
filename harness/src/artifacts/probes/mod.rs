mod apply;
mod parse;
mod rules;
mod statics;

use super::summary::{bounded, MAX_CODE_CHARS, MAX_PATH_CHARS};
use super::{sha256_hex, FindingRow, ProbeOutcome, ProbeRow};
use crate::protected::ProtectedPaths;
use std::path::PathBuf;
use std::time::Duration;

pub use apply::{run_apply, Base};
pub use parse::{parse, ChangeKind, FileChange, ParseError, ParsedPatch};

pub const PROBE_VERSION: &str = "probes/1";
pub const MAX_FINDINGS_PER_PROBE: usize = 20;
pub const DEFAULT_BINARY_ESCALATION_BYTES: u64 = 1024 * 1024;
pub const DEFAULT_APPLY_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Reject,
    Escalate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Flag,
    Fail(Disposition),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub code: &'static str,
    pub path: Option<String>,
    pub line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub probe: &'static str,
    pub outcome: Outcome,
    pub findings: Vec<Finding>,
    pub total: u32,
}

#[derive(Debug, Clone)]
pub struct ProbeConfig {
    pub git: PathBuf,
    pub binary_escalation_bytes: u64,
    pub apply_timeout: Duration,
    pub scratch_dir: Option<PathBuf>,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            git: PathBuf::from("git"),
            binary_escalation_bytes: DEFAULT_BINARY_ESCALATION_BYTES,
            apply_timeout: DEFAULT_APPLY_TIMEOUT,
            scratch_dir: None,
        }
    }
}

pub(crate) struct Collector {
    probe: &'static str,
    flagged: bool,
    fail: Option<Disposition>,
    findings: Vec<Finding>,
    total: u32,
}

impl Collector {
    pub(crate) fn new(probe: &'static str) -> Self {
        Self {
            probe,
            flagged: false,
            fail: None,
            findings: Vec::new(),
            total: 0,
        }
    }

    fn record(&mut self, code: &'static str, path: Option<&str>, line: Option<u32>) {
        self.total = self.total.saturating_add(1);
        if self.findings.len() < MAX_FINDINGS_PER_PROBE {
            self.findings.push(Finding {
                code: &code[..code.len().min(MAX_CODE_CHARS)],
                path: path.map(|path| bounded(path, MAX_PATH_CHARS)),
                line,
            });
        }
    }

    pub(crate) fn flag(&mut self, code: &'static str, path: Option<&str>, line: Option<u32>) {
        self.flagged = true;
        self.record(code, path, line);
    }

    pub(crate) fn fail(
        &mut self,
        disposition: Disposition,
        code: &'static str,
        path: Option<&str>,
        line: Option<u32>,
    ) {
        self.fail = Some(match (self.fail, disposition) {
            (Some(Disposition::Reject), _) | (_, Disposition::Reject) => Disposition::Reject,
            _ => Disposition::Escalate,
        });
        self.record(code, path, line);
    }

    pub(crate) fn done(self) -> ProbeResult {
        let outcome = match (self.fail, self.flagged) {
            (Some(disposition), _) => Outcome::Fail(disposition),
            (None, true) => Outcome::Flag,
            (None, false) => Outcome::Pass,
        };
        ProbeResult {
            probe: self.probe,
            outcome,
            findings: self.findings,
            total: self.total,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Reject,
    Escalate,
    Clear,
}

pub fn decision(results: &[ProbeResult]) -> Decision {
    let mut escalate = false;
    for result in results {
        match result.outcome {
            Outcome::Fail(Disposition::Reject) => return Decision::Reject,
            Outcome::Fail(Disposition::Escalate) => escalate = true,
            Outcome::Pass | Outcome::Flag => {}
        }
    }
    if escalate {
        Decision::Escalate
    } else {
        Decision::Clear
    }
}

pub fn rows(results: &[ProbeResult]) -> Vec<ProbeRow> {
    results
        .iter()
        .map(|result| ProbeRow {
            probe: result.probe.to_string(),
            outcome: match result.outcome {
                Outcome::Pass => ProbeOutcome::Pass,
                Outcome::Flag => ProbeOutcome::Flag,
                Outcome::Fail(_) => ProbeOutcome::Fail,
            },
            findings: result.total,
        })
        .collect()
}

pub fn finding_rows(results: &[ProbeResult], max: usize) -> Vec<FindingRow> {
    results
        .iter()
        .filter(|result| result.outcome != Outcome::Pass)
        .flat_map(|result| {
            result.findings.iter().map(|finding| FindingRow {
                probe: result.probe.to_string(),
                code: finding.code.to_string(),
                path: finding.path.clone(),
                line: finding.line,
            })
        })
        .take(max)
        .collect()
}

pub struct StaticInput<'a> {
    pub bytes: &'a [u8],
    pub expected_sha256: &'a str,
    pub protected: &'a ProtectedPaths,
    pub config: &'a ProbeConfig,
}

pub fn run_static(input: &StaticInput<'_>) -> Vec<ProbeResult> {
    let mut results = vec![hash_probe(input.bytes, input.expected_sha256)];
    match parse(input.bytes) {
        Ok(patch) => results.extend(statics::run(&patch, input.protected, input.config)),
        Err(ParseError(code)) => {
            let mut format = Collector::new("format");
            format.fail(Disposition::Reject, code, None, None);
            results.push(format.done());
        }
    }
    results
}

fn hash_probe(bytes: &[u8], expected: &str) -> ProbeResult {
    let mut probe = Collector::new("hash");
    if sha256_hex(bytes) != expected {
        probe.fail(Disposition::Reject, "sha256_mismatch", None, None);
    }
    probe.done()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::artifacts::probes::parse::tests::{added_file, modified_file};

    pub(crate) fn protected() -> ProtectedPaths {
        ProtectedPaths::with_config_dir(std::path::Path::new("/nonexistent-repo"), None)
    }

    pub(crate) fn probes_for(patch: &str) -> Vec<ProbeResult> {
        let config = ProbeConfig::default();
        let protected = protected();
        run_static(&StaticInput {
            bytes: patch.as_bytes(),
            expected_sha256: &sha256_hex(patch.as_bytes()),
            protected: &protected,
            config: &config,
        })
    }

    pub(crate) fn outcome_of(results: &[ProbeResult], probe: &str) -> Outcome {
        results
            .iter()
            .find(|result| result.probe == probe)
            .unwrap_or_else(|| panic!("no probe {probe}"))
            .outcome
    }

    #[test]
    fn a_clean_patch_passes_every_probe_and_clears() {
        let patch = format!(
            "{}{}",
            modified_file("src/lib.rs", "let a = 1;", "let a = 2;"),
            added_file("docs/notes.txt", "100644", "plain words")
        );
        let results = probes_for(&patch);
        assert!(
            results.iter().all(|r| r.outcome == Outcome::Pass),
            "{results:?}"
        );
        assert_eq!(decision(&results), Decision::Clear);
        assert!(finding_rows(&results, 10).is_empty());
        let rows = rows(&results);
        assert_eq!(rows.len(), results.len());
        assert!(rows.iter().all(|row| row.outcome == ProbeOutcome::Pass));
    }

    #[test]
    fn a_hash_that_does_not_match_the_bytes_is_rejected() {
        let patch = added_file("a.txt", "100644", "x");
        let config = ProbeConfig::default();
        let protected = protected();
        let results = run_static(&StaticInput {
            bytes: patch.as_bytes(),
            expected_sha256: &sha256_hex(b"other"),
            protected: &protected,
            config: &config,
        });
        assert_eq!(
            outcome_of(&results, "hash"),
            Outcome::Fail(Disposition::Reject)
        );
        assert_eq!(decision(&results), Decision::Reject);
    }

    #[test]
    fn a_patch_that_does_not_parse_is_rejected_with_a_fixed_code() {
        let results = probes_for("this is not a patch\n");
        assert_eq!(
            outcome_of(&results, "format"),
            Outcome::Fail(Disposition::Reject)
        );
        assert_eq!(results[1].findings[0].code, "unexpected_line");
        assert_eq!(decision(&results), Decision::Reject);
    }

    #[test]
    fn a_reject_outranks_an_escalation_and_findings_are_bounded() {
        let mut collector = Collector::new("p");
        collector.fail(Disposition::Escalate, "a", Some("x"), Some(1));
        collector.fail(Disposition::Reject, "b", None, None);
        collector.fail(Disposition::Escalate, "c", None, None);
        for _ in 0..(MAX_FINDINGS_PER_PROBE + 5) {
            collector.flag("d", Some(&"p".repeat(1000)), None);
        }
        let result = collector.done();
        assert_eq!(result.outcome, Outcome::Fail(Disposition::Reject));
        assert_eq!(result.findings.len(), MAX_FINDINGS_PER_PROBE);
        assert_eq!(result.total as usize, MAX_FINDINGS_PER_PROBE + 5 + 3);
        assert_eq!(
            result.findings[3].path.as_ref().unwrap().chars().count(),
            MAX_PATH_CHARS
        );
        let escalation = ProbeResult {
            outcome: Outcome::Fail(Disposition::Escalate),
            ..result.clone()
        };
        assert_eq!(decision(&[escalation]), Decision::Escalate);
        assert_eq!(finding_rows(&[result], 2).len(), 2);
    }
}
