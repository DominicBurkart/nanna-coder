use crate::tool_contract::{ErrorCode, ToolOutcome};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;

const ECHO_MAX_LINES: usize = 40;
const ECHO_LINE_CHARS: usize = 200;
const REAL_LINES_SHOWN: usize = 4;
const REAL_LINE_CHARS: usize = 100;
const ALREADY_APPLIED_MIN_CHARS: usize = 12;

pub(super) const REPEAT_APPLIED_NOTE: &str = "This call is identical to an earlier replace that succeeded in this session and it applied again; check that you are not looping.";

pub(super) const REPEAT_NOTE: &str = "This call is identical to an earlier replace that succeeded in this session, so that edit is probably already in place; read_file to check.";

#[derive(Default)]
pub(super) struct ReplaceMemory {
    succeeded: Mutex<HashSet<u64>>,
}

impl ReplaceMemory {
    fn key(path: &str, old: &str, new: &str, line: Option<u32>) -> u64 {
        let mut hasher = DefaultHasher::new();
        (path, old, new, line).hash(&mut hasher);
        hasher.finish()
    }

    pub(super) fn seen(&self, path: &str, old: &str, new: &str, line: Option<u32>) -> bool {
        self.succeeded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&Self::key(path, old, new, line))
    }

    pub(super) fn record(&self, path: &str, old: &str, new: &str, line: Option<u32>) {
        self.succeeded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(Self::key(path, old, new, line));
    }
}

fn cut_line(line: &str, limit: usize) -> String {
    if line.chars().count() <= limit {
        return line.to_string();
    }
    let kept: String = line.chars().take(limit).collect();
    format!("{kept}...")
}

pub(super) fn echo_of(new: &str) -> Option<String> {
    let text = new.replace("\r\n", "\n");
    let body = text.trim_end_matches('\n');
    if body.trim().is_empty() {
        return None;
    }
    let lines: Vec<&str> = body.split('\n').collect();
    let mut shown: Vec<String> = lines
        .iter()
        .take(ECHO_MAX_LINES)
        .map(|line| cut_line(line, ECHO_LINE_CHARS))
        .collect();
    if lines.len() > ECHO_MAX_LINES {
        shown.push(format!("[{} more lines]", lines.len() - ECHO_MAX_LINES));
    }
    Some(shown.join("\n"))
}

fn already_applied_line(content: &str, old: &str, new: &str) -> Option<usize> {
    let wanted = new.replace("\r\n", "\n");
    let wanted = wanted.trim_matches('\n');
    if wanted.trim().chars().count() < ALREADY_APPLIED_MIN_CHARS {
        return None;
    }
    if old.replace("\r\n", "\n").contains(wanted) {
        return None;
    }
    let normalised = content.replace("\r\n", "\n");
    let index = normalised.find(wanted)?;
    if normalised[index + wanted.len()..].contains(wanted) {
        return None;
    }
    Some(normalised[..index].matches('\n').count() + 1)
}

fn unique_first_line_hit(content: &str, old: &str) -> Option<usize> {
    let first = old.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut hits = content
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(first))
        .map(|(index, _)| index + 1);
    let only = hits.next()?;
    hits.next().is_none().then_some(only)
}

pub(super) fn repeat_at_unmatched_line(
    repeated: bool,
    line: Option<u32>,
    starts: &[usize],
    path: &str,
    listed: &str,
) -> Option<ToolOutcome> {
    let wanted = line? as usize;
    if !repeated || starts.contains(&wanted) {
        return None;
    }
    Some(
        ToolOutcome::failure(
            ErrorCode::NoMatch,
            format!(
                "no occurrence of old starts on line {wanted} of {path}; occurrences start at {listed}"
            ),
        )
        .with_hint(format!(
            "{REPEAT_NOTE}\nset line to one of the listed start lines"
        )),
    )
}

pub(super) fn annotate_no_match(
    outcome: &mut ToolOutcome,
    content: &str,
    old: &str,
    new: &str,
    repeated: bool,
) {
    let mut notes: Vec<String> = Vec::new();
    if repeated {
        notes.push(REPEAT_NOTE.to_string());
    }
    if let Some(line) = already_applied_line(content, old, new) {
        notes.push(format!(
            "The text of new already appears at line {line}, so this edit was probably already applied; read_file to check before editing again."
        ));
    }
    if let Some(hit) = unique_first_line_hit(content, old) {
        let real: Vec<String> = content
            .lines()
            .skip(hit - 1)
            .take(REAL_LINES_SHOWN)
            .map(|line| cut_line(line, REAL_LINE_CHARS))
            .collect();
        notes.push(format!(
            "The file has, from line {hit}:\n{}",
            real.join("\n")
        ));
    }
    if notes.is_empty() {
        return;
    }
    let mut hint = notes.join("\n");
    if let Some(existing) = outcome.hint.take() {
        hint.push('\n');
        hint.push_str(&existing);
    }
    outcome.hint = Some(hint);
}

#[cfg(test)]
mod tests {
    use super::super::replace::ReplaceTool;
    use crate::protected::ProtectedPaths;
    use crate::tool_contract::Typed;
    use crate::tools::Tool;
    use serde_json::{json, Value};
    use tempfile::TempDir;

    fn tool(dir: &TempDir) -> Typed<ReplaceTool> {
        Typed(ReplaceTool::new(
            dir.path().to_path_buf(),
            None,
            ProtectedPaths::for_repo(dir.path()),
        ))
    }

    async fn run(tool: &Typed<ReplaceTool>, args: Value) -> Value {
        tool.execute(args).await.unwrap()
    }

    fn put(dir: &TempDir, name: &str, content: &str) {
        std::fs::write(dir.path().join(name), content).unwrap();
    }

    fn get(dir: &TempDir, name: &str) -> String {
        std::fs::read_to_string(dir.path().join(name)).unwrap()
    }

    #[tokio::test]
    async fn a_success_echoes_the_text_now_at_the_edited_lines() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");

        let result = run(
            &tool(&dir),
            json!({"path": "a.rs", "old": "fn b() {}", "new": "fn b() {\n    1;\n}"}),
        )
        .await;

        assert_eq!(result["data"]["now_reads"], "fn b() {\n    1;\n}");
    }

    #[tokio::test]
    async fn a_long_echo_is_capped_and_says_so() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.txt", "start\n");
        let new: String = (0..100).map(|n| format!("line {n}\n")).collect();

        let result = run(
            &tool(&dir),
            json!({"path": "a.txt", "old": "start", "new": new}),
        )
        .await;

        let echo = result["data"]["now_reads"].as_str().unwrap();
        assert!(echo.starts_with("line 0\n"));
        assert!(!echo.contains("line 99"));
        assert!(echo.contains("more lines"));
    }

    #[tokio::test]
    async fn a_deletion_has_no_echo() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.txt", "keep\ndrop me\nkeep too\n");

        let result = run(
            &tool(&dir),
            json!({"path": "a.txt", "old": "drop me\n", "new": ""}),
        )
        .await;

        assert_eq!(result["ok"], true);
        assert!(result["data"]["now_reads"].is_null());
    }

    #[tokio::test]
    async fn a_retry_of_an_applied_edit_says_the_new_text_is_already_present() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
        let args = json!({"path": "a.rs", "old": "fn b() {}", "new": "fn b_renamed() {}"});
        let first = run(&tool(&dir), args.clone()).await;
        assert_eq!(first["ok"], true);

        let second = run(&tool(&dir), args).await;

        assert_eq!(second["error_code"], "no_match");
        let hint = second["hint"].as_str().unwrap();
        assert!(hint.contains("new already appears at line 2"));
        assert!(hint.contains("already applied"));
        assert_eq!(
            get(&dir, "a.rs"),
            "fn a() {}\nfn b_renamed() {}\nfn c() {}\n"
        );
    }

    #[tokio::test]
    async fn a_new_that_is_part_of_old_is_not_reported_as_already_applied() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.rs", "let t = compute_total(a, b);\n");

        let result = run(
            &tool(&dir),
            json!({"path": "a.rs", "old": "compute_total(a, b) + typo", "new": "compute_total(a, b)"}),
        )
        .await;

        assert_eq!(result["error_code"], "no_match");
        assert!(!result["hint"].as_str().unwrap_or("").contains("already"));
    }

    #[tokio::test]
    async fn a_new_that_occurs_several_times_is_not_reported_as_already_applied() {
        let dir = TempDir::new().unwrap();
        put(
            &dir,
            "a.py",
            "def f():\n    raise ValueError\ndef g():\n    raise ValueError\n    if x:\n        y()\n",
        );

        let result = run(
            &tool(&dir),
            json!({"path": "a.py", "old": "    if x:\n      y()", "new": "    raise ValueError"}),
        )
        .await;

        assert_eq!(result["error_code"], "no_match");
        assert!(!result["hint"].as_str().unwrap_or("").contains("already"));
    }

    #[tokio::test]
    async fn the_notes_come_before_a_hint_the_base_error_already_set() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.txt", "12  total = 1\nrest\n");

        let result = run(
            &tool(&dir),
            json!({"path": "a.txt", "old": "12  total = 1\n13  other()", "new": "q"}),
        )
        .await;

        let hint = result["hint"].as_str().unwrap();
        assert!(hint.starts_with("The file has, from line 1:"), "{hint}");
        assert!(hint.contains("line numbers"), "{hint}");
    }

    #[tokio::test]
    async fn a_tiny_new_is_not_reported_as_already_applied() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.txt", "x\ny\n");

        let result = run(
            &tool(&dir),
            json!({"path": "a.txt", "old": "absent", "new": "x"}),
        )
        .await;

        assert!(!result["hint"].as_str().unwrap_or("").contains("already"));
    }

    #[tokio::test]
    async fn a_no_match_with_a_first_line_hit_shows_the_real_lines_there() {
        let dir = TempDir::new().unwrap();
        put(
            &dir,
            "a.py",
            "def f():\n    if cond:\n        mask = data.mask\n        run()\n    return 1\n",
        );

        let result = run(
            &tool(&dir),
            json!({"path": "a.py", "old": "if cond:\n        run()", "new": "pass"}),
        )
        .await;

        assert_eq!(result["error_code"], "no_match");
        let message = result["hint"].as_str().unwrap();
        assert!(message.contains(
            "file has, from line 2:\n    if cond:\n        mask = data.mask\n        run()"
        ));
    }

    #[tokio::test]
    async fn a_first_line_that_occurs_twice_gets_no_excerpt_that_could_mislead() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.py", "x = f()\nfirst\nsecond\nx = f()\nthird\n");

        let result = run(
            &tool(&dir),
            json!({"path": "a.py", "old": "x = f()\nmissing", "new": "q"}),
        )
        .await;

        assert_eq!(result["error_code"], "no_match");
        assert!(!result["hint"]
            .as_str()
            .unwrap_or("")
            .contains("file has, from line"));
    }

    #[tokio::test]
    async fn the_real_lines_excerpt_is_bounded() {
        let dir = TempDir::new().unwrap();
        let body: String = (0..50)
            .map(|n| format!("row {n} {}\n", "z".repeat(500)))
            .collect();
        put(&dir, "a.txt", &format!("anchor\n{body}"));

        let result = run(
            &tool(&dir),
            json!({"path": "a.txt", "old": "anchor\nmissing", "new": "q"}),
        )
        .await;

        let message = result["hint"].as_str().unwrap();
        assert!(!message.contains("row 20"));
        assert!(message.chars().count() < 800);
    }

    #[tokio::test]
    async fn repeating_an_earlier_success_that_no_longer_matches_is_called_out() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
        let replace = tool(&dir);
        let args = json!({"path": "a.rs", "old": "fn b() {}", "new": "fn b_renamed() {}"});
        let first = run(&replace, args.clone()).await;
        assert_eq!(first["ok"], true);

        let second = run(&replace, args).await;

        assert_eq!(second["error_code"], "no_match");
        let hint = second["hint"].as_str().unwrap();
        assert!(hint.contains("identical to an earlier replace that succeeded"));
    }

    #[tokio::test]
    async fn repeating_a_line_targeted_edit_whose_line_no_longer_matches_is_called_out() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.txt", "x = 1\nfoo\nx = 1\n");
        let replace = tool(&dir);
        let args = json!({"path": "a.txt", "old": "x = 1", "new": "x = 2", "line": 1});
        let first = run(&replace, args.clone()).await;
        assert_eq!(first["ok"], true);

        let second = run(&replace, args).await;

        assert_eq!(second["error_code"], "no_match");
        assert!(second["hint"]
            .as_str()
            .unwrap()
            .contains("identical to an earlier replace that succeeded"));
        assert!(second["message"]
            .as_str()
            .unwrap()
            .contains("occurrences start at line 3"));
        assert_eq!(get(&dir, "a.txt"), "x = 2\nfoo\nx = 1\n");
    }

    #[tokio::test]
    async fn the_same_text_edited_at_a_different_line_is_not_a_repeat() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.txt", "x = 1\nfoo\nx = 1\n");
        let replace = tool(&dir);
        run(
            &replace,
            json!({"path": "a.txt", "old": "x = 1", "new": "x = 2", "line": 1}),
        )
        .await;

        let second = run(
            &replace,
            json!({"path": "a.txt", "old": "x = 1", "new": "x = 2", "line": 3}),
        )
        .await;

        assert_eq!(second["ok"], true);
        assert!(second["data"]["warning"].is_null());
    }

    #[tokio::test]
    async fn every_note_together_stays_inside_the_budget_the_loop_allows() {
        let dir = TempDir::new().unwrap();
        let wide = "w".repeat(400);
        put(&dir, "a.txt", "beta\nx\n");
        let replace = tool(&dir);
        let args = json!({"path": "a.txt", "old": "beta\nx", "new": "gamma long enough new text"});
        run(&replace, args.clone()).await;
        put(
            &dir,
            "a.txt",
            &format!("beta2\n{wide}\n{wide}\n{wide}\n{wide}\n{wide}\n{wide}\n{wide}\ngamma long enough new text\n"),
        );

        let result = run(&replace, args).await;

        assert_eq!(result["error_code"], "no_match");
        let hint = result["hint"].as_str().unwrap();
        assert!(hint.contains("identical to an earlier"));
        assert!(hint.contains("already appears"));
        assert!(hint.contains("file has, from line 1"));
        assert!(hint.chars().count() <= 1000, "{}", hint.chars().count());
        assert!(result["message"].as_str().unwrap().chars().count() <= 500);
    }

    #[tokio::test]
    async fn a_different_call_after_a_success_is_not_called_a_repeat() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
        let replace = tool(&dir);
        run(
            &replace,
            json!({"path": "a.rs", "old": "fn b() {}", "new": "fn b_renamed() {}"}),
        )
        .await;

        let second = run(
            &replace,
            json!({"path": "a.rs", "old": "fn zzz() {}", "new": "fn yyy() {}"}),
        )
        .await;

        assert!(!second["hint"]
            .as_str()
            .unwrap_or("")
            .contains("identical to an earlier"));
    }

    #[tokio::test]
    async fn a_repeat_that_succeeds_again_carries_a_warning() {
        let dir = TempDir::new().unwrap();
        put(&dir, "a.txt", "x = 1\nfoo\nx = 1\n");
        let replace = tool(&dir);
        let args = json!({"path": "a.txt", "old": "x = 1", "new": "x = 2", "line": 1});
        let first = run(&replace, args.clone()).await;
        assert!(first["data"]["warning"].is_null());
        put(&dir, "a.txt", "x = 1\nfoo\nx = 1\n");

        let second = run(&replace, args).await;

        assert_eq!(second["ok"], true);
        assert!(second["data"]["warning"]
            .as_str()
            .unwrap()
            .contains("identical to an earlier replace that succeeded"));
        let warning = second["data"]["warning"].as_str().unwrap();
        assert!(!warning.contains("already in place"), "{warning}");
        assert!(warning.contains("applied again"), "{warning}");
    }
}
