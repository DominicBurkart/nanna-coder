use harness::conflict::{parse_check, Language};

const BOUND: u64 = 15;

fn duplicates(language: Language, source: &str) -> Vec<String> {
    parse_check(language, Some(""), Some(""), source)
        .duplicates
        .into_iter()
        .map(|definition| definition.path)
        .collect()
}

fn flow(name: &str) -> String {
    format!(
        "[[flow]]\nname = \"{name}\"\n\n[flow.outcome]\nmode = \"draft_pr\"\nblocking = \"required\"\n\n[flow.outcome.extra]\nlevel = 1\n\n"
    )
}

#[test]
fn array_of_tables_with_sub_tables_has_no_duplicates_for_one_two_and_three_elements() {
    for count in 1..=3 {
        let source: String = ["a", "b", "c"][..count].iter().map(|n| flow(n)).collect();
        assert_eq!(
            duplicates(Language::Toml, &source),
            Vec::<String>::new(),
            "{count}"
        );
    }
}

#[test]
fn array_of_tables_sub_tables_after_a_nested_array_stay_scoped_to_their_element() {
    let element = |name: &str| {
        format!("[[flow]]\nname = \"{name}\"\n\n[[flow.step]]\nid = 1\n\n[flow.outcome]\nmode = \"x\"\n\n")
    };
    let source = format!("{}{}", element("a"), element("b"));
    assert_eq!(duplicates(Language::Toml, &source), Vec::<String>::new());
}

#[test]
fn a_repeated_key_inside_one_array_element_is_still_a_duplicate() {
    let source = format!(
        "{}[[flow]]\nname = \"b\"\n\n[flow.outcome]\nmode = \"x\"\nmode = \"y\"\n",
        flow("a")
    );
    assert!(!duplicates(Language::Toml, &source).is_empty());
}

#[test]
fn a_repeated_sub_table_inside_one_array_element_is_still_a_duplicate() {
    let source =
        "[[flow]]\nname = \"a\"\n\n[flow.outcome]\nmode = \"x\"\n\n[flow.outcome]\nmode = \"y\"\n";
    assert!(!duplicates(Language::Toml, source).is_empty());
}

#[test]
fn json_arrays_of_objects_do_not_collide() {
    let source =
        "{\"items\": [{\"id\": 1, \"opts\": {\"a\": 1}}, {\"id\": 2, \"opts\": {\"a\": 2}}]}\n";
    assert_eq!(duplicates(Language::Json, source), Vec::<String>::new());
    let repeated = "{\"items\": [{\"id\": 1, \"id\": 2}]}\n";
    assert!(!duplicates(Language::Json, repeated).is_empty());
}

#[test]
fn yaml_sequences_of_maps_do_not_collide() {
    let source = "items:\n  - id: 1\n    opts:\n      a: 1\n  - id: 2\n    opts:\n      a: 2\n";
    assert_eq!(duplicates(Language::Yaml, source), Vec::<String>::new());
    let repeated = "items:\n  - id: 1\n    id: 2\n";
    assert!(!duplicates(Language::Yaml, repeated).is_empty());
}

#[test]
fn same_method_in_two_scopes_is_not_a_duplicate() {
    let rust = "struct A;\nstruct B;\nimpl A { fn run(&self) {} }\nimpl B { fn run(&self) {} }\nfn one() { fn helper() {} }\nfn two() { fn helper() {} }\n";
    assert_eq!(duplicates(Language::Rust, rust), Vec::<String>::new());
    let python = "class A:\n    def run(self):\n        pass\n\nclass B:\n    def run(self):\n        pass\n\ndef one():\n    def helper():\n        pass\n\ndef two():\n    def helper():\n        pass\n";
    assert_eq!(duplicates(Language::Python, python), Vec::<String>::new());
}

#[test]
fn same_method_twice_in_one_scope_is_a_duplicate() {
    let rust = "struct A;\nimpl A { fn run(&self) {} fn run(&self) {} }\n";
    assert!(!duplicates(Language::Rust, rust).is_empty());
    let python = "class A:\n    def run(self):\n        pass\n\n    def run(self):\n        pass\n";
    assert!(!duplicates(Language::Python, python).is_empty());
}

#[test]
fn a_table_whose_name_only_starts_like_an_array_name_is_not_scoped_to_it() {
    let source = "[[a]]\nx = 1\n\n[ab.c]\ny = 1\n\n[[a]]\nx = 2\n\n[ab.c]\ny = 2\n";
    assert!(!duplicates(Language::Toml, source).is_empty());
}

#[test]
fn a_duplicate_that_a_side_already_had_does_not_excuse_one_more() {
    let ours = "fn a() {}\nfn a() {}\n";
    let one_more = "fn a() {}\nfn a() {}\nfn a() {}\n";
    assert!(!parse_check(Language::Rust, Some(ours), Some(""), one_more)
        .duplicates
        .is_empty());
    assert!(parse_check(Language::Rust, Some(ours), Some(""), ours)
        .duplicates
        .is_empty());
}

#[test]
fn a_large_array_of_tables_is_checked_in_bounded_time() {
    let mut source: String = (0..20_000)
        .map(|index| format!("[[flow]]\nname = \"n{index}\"\n\n"))
        .collect();
    source.extend((0..20_000).map(|index| format!("[other.n{index}]\nmode = \"x\"\n\n")));
    let started = std::time::Instant::now();
    let found = duplicates(Language::Toml, &source);
    let elapsed = started.elapsed();
    assert!(found.is_empty());
    assert!(
        elapsed < std::time::Duration::from_secs(BOUND),
        "elapsed {elapsed:?}"
    );
}
