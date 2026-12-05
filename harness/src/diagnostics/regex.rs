use crate::tool_contract::{Diagnostic, Severity};

pub fn parse_regex(output: &str, pattern: &str) -> Vec<Diagnostic> {
    let Ok(re) = ::regex::Regex::new(pattern) else {
        return Vec::new();
    };
    let names: Vec<&str> = re.capture_names().flatten().collect();
    if !names.contains(&"file") || !names.contains(&"line") {
        return Vec::new();
    }
    re.captures_iter(output)
        .filter_map(|caps| {
            let text = |name: &str| caps.name(name).map(|m| m.as_str().to_string());
            let number = |name: &str| text(name).and_then(|t| t.trim().parse::<u32>().ok());
            let severity = match text("severity").as_deref().map(str::to_ascii_lowercase) {
                Some(s) if s.starts_with("warn") => Severity::Warning,
                Some(s) if s.starts_with("note") || s.starts_with("info") => Severity::Note,
                _ => Severity::Error,
            };
            Some(Diagnostic {
                file: text("file")?,
                line: number("line")?,
                col: number("col").unwrap_or(0),
                severity,
                code: text("code"),
                message: text("message").unwrap_or_default(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATTERN: &str =
        r"(?m)^(?P<file>[^:\n]+):(?P<line>\d+): (?P<severity>\w+): (?P<message>.+)$";

    #[test]
    fn the_severity_word_picks_warning_note_or_error() {
        let output = "a.rs:1: warning: w\nb.rs:2: Note: n\nc.rs:3: info: i\nd.rs:4: fatal: e\n";

        let found = parse_regex(output, PATTERN);

        let severities: Vec<Severity> = found.iter().map(|d| d.severity).collect();
        assert_eq!(
            severities,
            [
                Severity::Warning,
                Severity::Note,
                Severity::Note,
                Severity::Error
            ]
        );
    }

    #[test]
    fn a_pattern_without_the_required_groups_or_that_does_not_compile_finds_nothing() {
        assert!(parse_regex("a:1: x", r"(?P<file>\w+):(?P<count>\d+)").is_empty());
        assert!(parse_regex("a:1: x", "(").is_empty());
    }

    #[test]
    fn a_match_without_a_numeric_line_is_skipped() {
        assert!(parse_regex("a.rs: oops", r"(?P<file>\w+\.rs): (?P<line>\w+)").is_empty());
    }
}
