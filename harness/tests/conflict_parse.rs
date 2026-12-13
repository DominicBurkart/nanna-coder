use harness::conflict::{MarkedFile, ParseError, Side};
use proptest::prelude::*;

const DIFF3: &str =
    "top\n<<<<<<< HEAD\nours\n||||||| base\nold\n=======\ntheirs\n>>>>>>> other\nbottom\n";
const MERGE: &str = "top\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> other\nbottom\n";

#[test]
fn a_diff3_region_carries_ours_base_and_theirs() {
    let file = MarkedFile::parse("a.txt", DIFF3).unwrap();
    let hunks: Vec<_> = file.hunks().collect();
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].ours, "ours\n");
    assert_eq!(hunks[0].base.as_deref(), Some("old\n"));
    assert_eq!(hunks[0].theirs, "theirs\n");
    assert_eq!(hunks[0].start_line, 2);
}

#[test]
fn a_merge_style_region_has_no_base_and_the_same_id() {
    let merge = MarkedFile::parse("a.txt", MERGE).unwrap();
    let diff3 = MarkedFile::parse("a.txt", DIFF3).unwrap();
    let hunk = merge.hunks().next().unwrap();
    assert_eq!(hunk.base, None);
    assert_eq!(hunk.id, diff3.hunks().next().unwrap().id);
}

#[test]
fn ids_ignore_labels_and_position_but_not_path_or_content() {
    let id = |path: &str, text: &str| {
        MarkedFile::parse(path, text)
            .unwrap()
            .hunks()
            .next()
            .unwrap()
            .id
            .clone()
    };
    let moved = format!("x\ny\n{}", MERGE.replace("HEAD", "abc123"));
    assert_eq!(id("a", MERGE), id("a", &moved));
    assert_ne!(id("a", MERGE), id("b", MERGE));
    assert_ne!(id("a", MERGE), id("a", &MERGE.replace("theirs", "else")));
}

#[test]
fn identical_regions_get_distinct_ids() {
    let file = MarkedFile::parse("a", &format!("{MERGE}{MERGE}")).unwrap();
    let ids: Vec<_> = file.hunks().map(|hunk| hunk.id.clone()).collect();
    assert_ne!(ids[0], ids[1]);
    assert_eq!(file.hunk(&ids[1]).unwrap().start_line, 9);
}

#[test]
fn rendering_without_resolutions_gives_the_input_back() {
    for text in [DIFF3, MERGE, "", "no newline", &DIFF3.replace('\n', "\r\n")] {
        let file = MarkedFile::parse("a", text).unwrap();
        assert_eq!(file.render(|_| None), text);
    }
}

#[test]
fn rendering_replaces_resolved_regions_and_keeps_lines_apart() {
    let file = MarkedFile::parse("a", MERGE).unwrap();
    assert_eq!(
        file.render(|_| Some("picked".into())),
        "top\npicked\nbottom\n"
    );
    assert_eq!(file.render(|_| Some(String::new())), "top\nbottom\n");
}

#[test]
fn composing_a_side_and_locating_its_lines() {
    let file = MarkedFile::parse("a", DIFF3).unwrap();
    assert_eq!(file.compose(Side::Ours).unwrap(), "top\nours\nbottom\n");
    assert_eq!(file.compose(Side::Base).unwrap(), "top\nold\nbottom\n");
    assert_eq!(file.compose(Side::Theirs).unwrap(), "top\ntheirs\nbottom\n");
    let id = file.hunks().next().unwrap().id.clone();
    assert_eq!(file.side_lines(&id, Side::Ours), Some(1..2));
    assert_eq!(
        MarkedFile::parse("a", MERGE).unwrap().compose(Side::Base),
        None
    );
}

#[test]
fn a_setext_underline_outside_a_region_is_text() {
    let file = MarkedFile::parse("a.md", "Title\n=======\n").unwrap();
    assert_eq!(file.hunks().count(), 0);
}

#[test]
fn a_larger_marker_size_leaves_shorter_markers_as_content() {
    let text = "<<<<<<<< a\n=======\n========\nx\n>>>>>>>> b\n";
    let file = MarkedFile::parse_with_marker_size("a", text, 8).unwrap();
    assert_eq!(file.hunks().next().unwrap().ours, "=======\n");
}

#[test]
fn broken_regions_are_errors() {
    assert_eq!(
        MarkedFile::parse("a", "<<<<<<< x\nours\n").unwrap_err(),
        ParseError::Unterminated { line: 1 }
    );
    assert_eq!(
        MarkedFile::parse("a", "<<<<<<< x\n<<<<<<< y\n").unwrap_err(),
        ParseError::Unexpected { line: 2 }
    );
    assert_eq!(
        MarkedFile::parse("a", "<<<<<<< x\n>>>>>>> y\n").unwrap_err(),
        ParseError::Unexpected { line: 2 }
    );
}

fn block() -> impl Strategy<Value = String> {
    prop::collection::vec("[a-z {}]{0,8}", 0..4)
        .prop_map(|lines| lines.iter().map(|line| format!("{line}\n")).collect())
}

proptest! {
    #[test]
    fn marked_text_round_trips(
        parts in prop::collection::vec((block(), block(), prop::option::of(block()), block()), 0..4),
        tail in block(),
    ) {
        let mut text = String::new();
        for (context, ours, base, theirs) in &parts {
            text.push_str(context);
            text.push_str("<<<<<<< o\n");
            text.push_str(ours);
            if let Some(base) = base {
                text.push_str("||||||| b\n");
                text.push_str(base);
            }
            text.push_str("=======\n");
            text.push_str(theirs);
            text.push_str(">>>>>>> t\n");
        }
        text.push_str(&tail);
        let file = MarkedFile::parse("p", &text).unwrap();
        prop_assert_eq!(file.render(|_| None), text);
        prop_assert_eq!(file.hunks().count(), parts.len());
        for (hunk, (_, ours, base, theirs)) in file.hunks().zip(&parts) {
            prop_assert_eq!(&hunk.ours, ours);
            prop_assert_eq!(&hunk.base, base);
            prop_assert_eq!(&hunk.theirs, theirs);
        }
        let ids: std::collections::HashSet<_> = file.hunks().map(|h| h.id.clone()).collect();
        prop_assert_eq!(ids.len(), parts.len());
    }

    #[test]
    fn resolving_one_region_keeps_the_other_ids(first in "[a-m]{1,6}", second in "[n-z]{1,6}") {
        let region = |word: &str| format!("<<<<<<< o\n{word}\n=======\n{word}2\n>>>>>>> t\n");
        let text = format!("{}mid\n{}", region(&first), region(&second));
        let file = MarkedFile::parse("p", &text).unwrap();
        let ids: Vec<_> = file.hunks().map(|h| h.id.clone()).collect();
        let partial = file.render(|h| (h.id == ids[0]).then(|| "done\n".to_string()));
        let again = MarkedFile::parse("p", &partial).unwrap();
        prop_assert_eq!(again.hunks().map(|h| h.id.clone()).collect::<Vec<_>>(), vec![ids[1].clone()]);
    }

    #[test]
    fn arbitrary_text_never_panics(text in "(<<<<<<<|=======|>>>>>>>|\\|\\|\\|\\|\\|\\|\\||[a-z ]|\n){0,60}") {
        if let Ok(file) = MarkedFile::parse("p", &text) {
            prop_assert_eq!(file.render(|_| None), text);
        }
    }
}
