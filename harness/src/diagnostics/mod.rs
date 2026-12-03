pub mod cargo_json;
pub mod regex;

pub use cargo_json::parse_cargo_json;
pub use regex::parse_regex;

use crate::plugins::types::DiagnosticsParser;
use crate::tool_contract::Diagnostic;
use std::collections::HashSet;

pub fn parse(parser: DiagnosticsParser, output: &str, pattern: Option<&str>) -> Vec<Diagnostic> {
    match parser {
        DiagnosticsParser::None => Vec::new(),
        DiagnosticsParser::CargoJson => parse_cargo_json(output),
        DiagnosticsParser::Regex => pattern
            .map(|pattern| parse_regex(output, pattern))
            .unwrap_or_default(),
    }
}

fn key(diagnostic: &Diagnostic) -> (&str, Option<&str>, &str) {
    (
        diagnostic.file.as_str(),
        diagnostic.code.as_deref(),
        diagnostic.message.as_str(),
    )
}

pub fn new_diagnostics(before: &[Diagnostic], after: &[Diagnostic]) -> Vec<Diagnostic> {
    let known: HashSet<_> = before.iter().map(key).collect();
    after
        .iter()
        .filter(|diagnostic| !known.contains(&key(diagnostic)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::types::DiagnosticsParser;
    use crate::tool_contract::{Diagnostic, Severity};

    const BROKEN: &str = r##"{"reason":"compiler-artifact","package_id":"path+file:///var/tmp/w2fx/warn#fx@0.1.0","fresh":false,"filenames":[]}
{"reason":"compiler-message","package_id":"path+file:///var/tmp/w2fx#fx@0.1.0","manifest_path":"/var/tmp/w2fx/Cargo.toml","message":{"$message_type":"diagnostic","children":[],"level":"error","message":"cannot find value `missing` in this scope","spans":[{"byte_end":115,"byte_start":108,"column_end":27,"column_start":20,"file_name":"src/main.rs","is_primary":true,"label":"not found in this scope","line_end":8,"line_start":8}],"code":{"code":"E0425","explanation":"..."}}}
{"reason":"compiler-message","package_id":"path+file:///var/tmp/w2fx#fx@0.1.0","manifest_path":"/var/tmp/w2fx/Cargo.toml","message":{"$message_type":"diagnostic","children":[],"level":"error","message":"mismatched types","spans":[{"byte_end":51,"byte_start":45,"column_end":11,"column_start":5,"file_name":"src/main.rs","is_primary":true,"label":"expected `u32`, found `&str`","line_end":3,"line_start":3},{"byte_end":18,"byte_start":15,"column_end":19,"column_start":16,"file_name":"src/main.rs","is_primary":false,"label":"expected `u32` because of return type","line_end":1,"line_start":1}],"code":{"code":"E0308","explanation":"..."}}}
{"reason":"compiler-message","package_id":"path+file:///var/tmp/w2fx#fx@0.1.0","manifest_path":"/var/tmp/w2fx/Cargo.toml","message":{"$message_type":"diagnostic","children":[],"level":"error","message":"mismatched types","spans":[{"byte_end":87,"byte_start":84,"column_end":21,"column_start":18,"file_name":"src/main.rs","is_primary":true,"label":"expected `i32`, found `&str`","line_end":7,"line_start":7},{"byte_end":81,"byte_start":78,"column_end":15,"column_start":12,"file_name":"src/main.rs","is_primary":false,"label":"expected due to this","line_end":7,"line_start":7}],"code":{"code":"E0308","explanation":"..."}}}
{"reason":"compiler-message","package_id":"path+file:///var/tmp/w2fx/warn#fx@0.1.0","manifest_path":"/var/tmp/w2fx/warn/Cargo.toml","message":{"$message_type":"diagnostic","children":[],"level":"warning","message":"unused variable: `unused`","spans":[{"byte_end":26,"byte_start":20,"column_end":15,"column_start":9,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":2,"line_start":2}],"code":{"code":"unused_variables","explanation":null}}}
{"reason":"compiler-message","package_id":"path+file:///var/tmp/w2fx#fx@0.1.0","manifest_path":"/var/tmp/w2fx/Cargo.toml","message":{"$message_type":"diagnostic","children":[],"level":"failure-note","message":"Some errors have detailed explanations: E0308, E0425.","spans":[],"code":null}}
{"reason":"compiler-message","package_id":"path+file:///var/tmp/w2fx#fx@0.1.0","manifest_path":"/var/tmp/w2fx/Cargo.toml","message":{"$message_type":"diagnostic","children":[],"level":"failure-note","message":"For more information about an error, try `rustc --explain E0308`.","spans":[],"code":null}}
{"reason":"build-finished","success":false}
"##;

    fn diag(file: &str, line: u32, code: Option<&str>, message: &str) -> Diagnostic {
        Diagnostic {
            file: file.to_string(),
            line,
            col: 1,
            severity: Severity::Error,
            code: code.map(str::to_string),
            message: message.to_string(),
        }
    }

    #[test]
    fn recorded_cargo_output_yields_every_error_and_warning_with_primary_spans() {
        let found = parse_cargo_json(BROKEN);
        let summary: Vec<(String, u32, u32, Severity, Option<String>, String)> = found
            .iter()
            .map(|d| {
                (
                    d.file.clone(),
                    d.line,
                    d.col,
                    d.severity,
                    d.code.clone(),
                    d.message.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "src/main.rs".to_string(),
                    8,
                    20,
                    Severity::Error,
                    Some("E0425".to_string()),
                    "cannot find value `missing` in this scope".to_string()
                ),
                (
                    "src/main.rs".to_string(),
                    3,
                    5,
                    Severity::Error,
                    Some("E0308".to_string()),
                    "mismatched types".to_string()
                ),
                (
                    "src/main.rs".to_string(),
                    7,
                    18,
                    Severity::Error,
                    Some("E0308".to_string()),
                    "mismatched types".to_string()
                ),
                (
                    "src/main.rs".to_string(),
                    2,
                    9,
                    Severity::Warning,
                    Some("unused_variables".to_string()),
                    "unused variable: `unused`".to_string()
                ),
            ]
        );
    }

    #[test]
    fn summary_notes_artifacts_and_junk_lines_are_ignored() {
        let noisy = format!(
            "not json at all\n{{\"reason\":\"build-finished\"}}\n\n{{broken\n{BROKEN}trailing junk"
        );
        assert_eq!(parse_cargo_json(&noisy), parse_cargo_json(BROKEN));
        assert!(parse_cargo_json("").is_empty());
    }

    #[test]
    fn a_message_without_any_span_is_not_a_located_diagnostic() {
        let line = r#"{"reason":"compiler-message","message":{"level":"error","message":"aborting due to 2 previous errors","spans":[],"code":null}}"#;
        assert!(parse_cargo_json(line).is_empty());
    }

    #[test]
    fn the_first_span_is_used_when_none_is_marked_primary() {
        let line = r#"{"reason":"compiler-message","message":{"level":"error","message":"m","spans":[{"file_name":"a.rs","line_start":4,"column_start":2,"is_primary":false}],"code":null}}"#;
        let found = parse_cargo_json(line);
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].file.as_str(), found[0].line, found[0].col),
            ("a.rs", 4, 2)
        );
        assert_eq!(found[0].code, None);
    }

    #[test]
    fn regex_parsing_reads_named_groups() {
        let pattern = r"(?m)^(?P<file>[^:\n]+):(?P<line>\d+):(?P<col>\d+): (?P<message>.+)$";
        let output = "pkg/a.go:12:5: undefined: foo\nok  pkg\npkg/b.go:3:1: syntax error\n";
        let found = parse_regex(output, pattern);
        assert_eq!(found.len(), 2);
        assert_eq!(
            (found[0].file.as_str(), found[0].line, found[0].col),
            ("pkg/a.go", 12, 5)
        );
        assert_eq!(found[0].message, "undefined: foo");
        assert_eq!(found[0].severity, Severity::Error);
        assert_eq!(found[1].message, "syntax error");
    }

    #[test]
    fn regex_optional_groups_default_and_code_is_captured() {
        let pattern = r"(?m)^(?P<file>\S+):(?P<line>\d+) (?P<code>[A-Z]\d+)$";
        let found = parse_regex("x.py:9 E501\n", pattern);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].col, 0);
        assert_eq!(found[0].code.as_deref(), Some("E501"));
        assert_eq!(found[0].message, "");
    }

    #[test]
    fn an_invalid_pattern_or_missing_required_groups_yield_nothing() {
        assert!(parse_regex("a:1", "(unclosed").is_empty());
        assert!(parse_regex("a:1", r"(?P<file>a):1").is_empty());
        assert!(parse_regex("a:1", r"(?P<line>\d+)").is_empty());
    }

    #[test]
    fn parse_dispatches_on_the_parser_kind() {
        assert!(parse(DiagnosticsParser::None, BROKEN, None).is_empty());
        assert_eq!(parse(DiagnosticsParser::CargoJson, BROKEN, None).len(), 4);
        let pattern = r"(?P<file>\w+):(?P<line>\d+)";
        assert_eq!(
            parse(DiagnosticsParser::Regex, "a:1", Some(pattern)).len(),
            1
        );
        assert!(parse(DiagnosticsParser::Regex, "a:1", None).is_empty());
    }

    #[test]
    fn new_diagnostics_is_a_set_difference_ignoring_line_shifts() {
        let before = vec![
            diag("a.rs", 10, Some("E1"), "old"),
            diag("a.rs", 20, Some("E2"), "gone"),
        ];
        let after = vec![
            diag("a.rs", 14, Some("E1"), "old"),
            diag("a.rs", 3, Some("E3"), "fresh"),
            diag("b.rs", 3, Some("E3"), "fresh"),
        ];
        let fresh = new_diagnostics(&before, &after);
        assert_eq!(
            fresh,
            vec![
                diag("a.rs", 3, Some("E3"), "fresh"),
                diag("b.rs", 3, Some("E3"), "fresh")
            ]
        );
    }

    #[test]
    fn new_diagnostics_handles_empty_sides() {
        let some = vec![diag("a.rs", 1, None, "m")];
        assert!(new_diagnostics(&some, &some).is_empty());
        assert!(new_diagnostics(&some, &[]).is_empty());
        assert_eq!(new_diagnostics(&[], &some), some);
    }
}
