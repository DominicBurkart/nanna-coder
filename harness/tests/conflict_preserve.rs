use harness::conflict::{preservation_check, Contributor, Language, LostChange};

const BASE: &str = "fn keep() {}\n\nfn old() {}\n";
const OURS: &str = "fn keep() {}\n\nfn old() {}\n\nfn ours() {}\n";
const THEIRS: &str = "fn keep() {}\n\nfn theirs() {}\n";

fn check(result: &str) -> Vec<harness::conflict::Dropped> {
    preservation_check(Language::Rust, Some(BASE), OURS, THEIRS, result)
}

#[test]
fn a_result_reflecting_both_sides_drops_nothing() {
    assert_eq!(
        check("fn keep() {}\n\nfn theirs() {}\n\nfn ours() {}\n"),
        vec![]
    );
}

#[test]
fn a_missing_addition_is_listed_with_its_side_and_name() {
    let dropped = check("fn keep() {}\n\nfn theirs() {}\n");
    assert!(dropped.iter().any(|d| d.side == Contributor::Ours
        && d.change == LostChange::AddedDefinition
        && d.text == "ours"));
    assert!(dropped.iter().any(|d| d.change == LostChange::AddedLine));
}

#[test]
fn a_removal_that_came_back_is_listed() {
    let dropped = check("fn keep() {}\n\nfn old() {}\n\nfn theirs() {}\n\nfn ours() {}\n");
    assert!(dropped.iter().any(|d| d.side == Contributor::Theirs
        && d.change == LostChange::RemovedDefinition
        && d.text == "old"));
    assert!(dropped.iter().any(|d| d.change == LostChange::RemovedLine));
}

#[test]
fn a_line_neither_side_touched_must_survive() {
    let dropped = check("fn theirs() {}\n\nfn ours() {}\n");
    assert!(dropped
        .iter()
        .any(|d| d.side == Contributor::Both && d.text == "keep"));
}

#[test]
fn indentation_and_trailing_commas_do_not_count_as_loss() {
    let dropped = preservation_check(
        Language::Json,
        Some("{\n\"a\": 1\n}\n"),
        "{\n\"a\": 1,\n\"b\": 2\n}\n",
        "{\n\"a\": 1,\n\"c\": 3\n}\n",
        "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": 3\n}\n",
    );
    assert_eq!(dropped, vec![]);
}

#[test]
fn without_a_base_every_side_line_is_an_addition() {
    let dropped = preservation_check(Language::Text, None, "a\nb\n", "a\nc\n", "a\nb\n");
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].side, Contributor::Theirs);
    assert_eq!(dropped[0].text, "c");
}

#[test]
fn the_same_addition_on_both_sides_is_needed_once() {
    let dropped = preservation_check(Language::Text, Some("a\n"), "a\nz\n", "a\nz\n", "a\nz\n");
    assert_eq!(dropped, vec![]);
}

proptest::proptest! {
    #[test]
    fn taking_the_only_changed_side_never_drops(
        base in proptest::collection::vec("[a-e]{1,2}", 0..8),
        changed in proptest::collection::vec("[a-e]{1,2}", 0..8),
    ) {
        let text = |lines: &[String]| lines.iter().map(|l| format!("{l}\n")).collect::<String>();
        let (base, changed) = (text(&base), text(&changed));
        proptest::prop_assert!(
            preservation_check(Language::Text, Some(&base), &changed, &base, &changed).is_empty()
        );
        proptest::prop_assert!(
            preservation_check(Language::Text, Some(&base), &base, &changed, &changed).is_empty()
        );
    }
}

#[test]
fn a_line_that_was_reflowed_is_not_a_loss_but_a_short_one_still_is() {
    let base = "a_first\n";
    let ours = "a_first\nlet total = compute(alpha, beta, gamma);\n";
    let reflowed = "a_first\nlet total = compute(\n    alpha,\n    beta,\n    gamma,\n);\n";
    assert_eq!(
        preservation_check(Language::Text, Some(base), ours, base, reflowed),
        vec![]
    );
    let short_ours = "a_first\nok(x);\n";
    let elsewhere = "a_first\nlet y = ok(x);\n";
    assert_eq!(
        preservation_check(Language::Text, Some(base), short_ours, base, elsewhere).len(),
        1
    );
}
