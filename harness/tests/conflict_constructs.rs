use nanna::conflict::{
    definitions, enclosing_unit, pre_resolve, preservation_check, syntax_errors, widen,
    Contributor, HunkId, Language, LostChange, MarkedFile, ParseError, Rule, Side,
};

fn paths(language: Language, source: &str) -> Vec<String> {
    let mut found: Vec<String> = definitions(language, source)
        .into_iter()
        .map(|definition| definition.path)
        .collect();
    found.sort();
    found
}

fn sorted(expected: &[&str]) -> Vec<String> {
    let mut expected: Vec<String> = expected.iter().map(|path| path.to_string()).collect();
    expected.sort();
    expected
}

fn marked(path: &str, before: &str, sides: [&str; 3], after: &str) -> MarkedFile {
    let [ours, base, theirs] = sides;
    let text = format!(
        "{before}<<<<<<< ours\n{ours}||||||| base\n{base}=======\n{theirs}>>>>>>> theirs\n{after}"
    );
    MarkedFile::parse(path, &text).unwrap()
}

fn rules(file: &MarkedFile) -> Vec<Rule> {
    pre_resolve(file)
        .into_iter()
        .map(|resolution| resolution.rule)
        .collect()
}

#[test]
fn every_rust_item_kind_is_a_definition() {
    let source = "use a::b as c;\nuse d::{self, e::f, g as h};\nuse i::*;\nstruct S;\n\
        enum E {}\nunion U { a: u8 }\nconst C: u8 = 0;\nstatic T: u8 = 0;\ntype A = u8;\n\
        const _: () = ();\nmacro_rules! m { () => {}; }\n\
        trait Q { type Item; fn required(&self); }\nimpl Q for S { fn required(&self) {} }\n";
    let expected = [
        "c",
        "d",
        "f",
        "h",
        "S",
        "E",
        "U",
        "C",
        "T",
        "A",
        "m",
        "Q",
        "Q::Item",
        "Q::required",
        "impl Q for S::required",
    ];
    assert_eq!(paths(Language::Rust, source), sorted(&expected));
}

#[test]
fn script_declarations_members_and_accessors_are_definitions() {
    let source = "export function a() {}\nfunction* g() {}\ninterface I {}\n\
        type T = number;\nenum K { X }\nexport const v = 1, w = 2;\nlet { d, e } = source;\n\
        var u = 3;\nclass C { get x() { return 1 } set y(n) {} static make() {} run() {} }\n\
        abstract class B {}\nnamespace N { export function inner() {} }\n\
        declare module M { }\nif (x) {}\n";
    let expected = [
        "a", "g", "I", "T", "K", "v", "w", "u", "C", "C::x", "C::y", "C::make", "C::run", "B", "N",
        "N::inner", "M",
    ];
    assert_eq!(paths(Language::TypeScript, source), sorted(&expected));
    let kinds: Vec<String> = definitions(Language::TypeScript, source)
        .into_iter()
        .map(|definition| definition.kind)
        .collect();
    for kind in ["getter", "setter", "static_method", "method_definition"] {
        assert!(kinds.iter().any(|found| found == kind), "{kind}: {kinds:?}");
    }
}

#[test]
fn go_specs_and_methods_are_definitions() {
    let source = "package p\nimport \"fmt\"\nconst A = 1\nconst (\n\tB = 2\n\tC = 3\n)\n\
        var x, y int\nvar (\n\tz int\n)\ntype S struct{}\ntype Alias = S\nfunc init() {}\n\
        func F() {}\nfunc (s *S) Run() {}\n";
    let expected = ["A", "B", "C", "x", "y", "z", "S", "Alias", "F", "S.Run"];
    assert_eq!(paths(Language::Go, source), sorted(&expected));
}

#[test]
fn data_formats_and_markdown_name_their_nested_entries() {
    let toml = "title = \"x\"\n[server]\nport = 1\n[[bin]]\nname = \"a\"\n[bin.extra]\nk = 1\n\
        [other]\n";
    let expected = [
        "title",
        "server",
        "server::port",
        "[0]::bin::name",
        "[0]::bin.extra",
        "[0]::bin.extra::k",
        "other",
    ];
    assert_eq!(paths(Language::Toml, toml), sorted(&expected));
    let yaml = "a: {b: 1, c: [2, 3]}\nlist:\n  - d: 4\n  - e: [{f: 5}]\n---\ng: 6\n";
    let expected = [
        "a",
        "a::b",
        "a::c",
        "list",
        "list::[0]::d",
        "list::[1]::e",
        "list::[1]::e::[0]::f",
        "document 1::g",
    ];
    assert_eq!(paths(Language::Yaml, yaml), sorted(&expected));
    let json = "{\"a\": [{\"b\": 1}]}";
    assert_eq!(paths(Language::Json, json), sorted(&["a", "a::[0]::b"]));
    let markdown = "lead\n\n# T\n\ntext\n\n## S\n\ny\n";
    assert_eq!(paths(Language::Markdown, markdown), sorted(&["T", "T::S"]));
    assert_eq!(paths(Language::Text, "fn a() {}"), sorted(&[]));
}

#[test]
fn a_hunk_widens_to_its_enclosing_definition() {
    let file = marked(
        "lib.rs",
        "fn outer() {\n",
        ["    a();\n", "    b();\n", "    c();\n"],
        "}\n",
    );
    let id = file.hunks().next().unwrap().id.clone();
    let unit = widen(&file, &id, Side::Ours).unwrap();
    assert_eq!(unit.name.as_deref(), Some("outer"));
    assert_eq!(widen(&file, &HunkId::from("missing"), Side::Ours), None);
    assert_eq!(enclosing_unit(Language::Text, "a\nb\n", 0..1).kind, "lines");
    assert!(!syntax_errors(Language::Rust, "fn (").unwrap().is_empty());
}

#[test]
fn hunk_ids_round_trip_and_later_hunks_have_their_own_lines() {
    let text = "<<<<<<< a\none\n=======\ntwo\n>>>>>>> b\nmid\n<<<<<<< a\nthree\n=======\n\
        four\n>>>>>>> b\n";
    let file = MarkedFile::parse("x.txt", text).unwrap();
    let ids: Vec<HunkId> = file.hunks().map(|hunk| hunk.id.clone()).collect();
    assert_eq!(HunkId::from(ids[0].as_str()), ids[0]);
    assert_eq!(ids[0].to_string(), ids[0].as_str());
    assert_eq!(file.side_lines(&ids[1], Side::Ours), Some(2..3));
    assert_eq!(file.side_lines(&HunkId::from("missing"), Side::Ours), None);
    let twice = "<<<<<<< a\n||||||| b\n||||||| c\n=======\n>>>>>>> d\n";
    assert_eq!(
        MarkedFile::parse("x.txt", twice),
        Err(ParseError::Unexpected { line: 3 })
    );
}

#[test]
fn losses_are_attributed_to_the_side_or_sides_that_lose() {
    let lost = |base: &str, ours: &str, theirs: &str, result: &str| {
        preservation_check(Language::Text, Some(base), ours, theirs, result)
            .into_iter()
            .map(|dropped| (dropped.side, dropped.change))
            .collect::<Vec<_>>()
    };
    let added = "keep\nshared\n";
    assert_eq!(
        lost("keep\n", added, added, "keep\n"),
        [(Contributor::Both, LostChange::AddedLine)]
    );
    assert_eq!(
        lost("keep\ngone\n", "keep\n", "keep\n", "keep\ngone\n"),
        [(Contributor::Both, LostChange::RemovedLine)]
    );
    assert_eq!(
        lost("keep\ngone\n", "keep\n", "keep\ngone\n", "keep\ngone\n"),
        [(Contributor::Ours, LostChange::RemovedLine)]
    );
}

#[test]
fn a_side_equal_to_the_base_yields_to_the_other() {
    let file = marked("a.txt", "", ["new\n", "old\n", "old\n"], "");
    assert_eq!(rules(&file), [Rule::OneSideUnchanged]);
}

#[test]
fn whitespace_in_a_file_that_does_not_parse_is_not_resolved() {
    let file = marked(
        "a.rs",
        "fn (\n",
        ["let a = 1;  \n", "let a = 1;\n", "let a = 1;\t\n"],
        "",
    );
    assert_eq!(rules(&file), []);
}

#[test]
fn independent_additions_in_two_places_are_both_resolved() {
    let text = "<<<<<<< a\nfn a() {}\n||||||| o\n=======\nfn b() {}\n>>>>>>> c\nfn mid() {}\n\
        <<<<<<< a\nfn c() {}\n||||||| o\n=======\nfn d() {}\n>>>>>>> c\n";
    let file = MarkedFile::parse("a.rs", text).unwrap();
    assert_eq!(rules(&file), [Rule::IndependentAdditions; 2]);
}

#[test]
fn additions_led_by_a_blank_line_are_still_independent() {
    let file = marked("a.rs", "", ["\nfn a() {}\n", "", "\nfn b() {}\n"], "");
    assert_eq!(rules(&file), [Rule::IndependentAdditions]);
}

#[test]
fn additions_that_cannot_simply_be_joined_are_left_alone() {
    let json = marked("a.json", "{\n", ["\"a\": 1\n", "", "\"b\": 2\n"], "}\n");
    assert_eq!(rules(&json), []);
    let default = ["export default function a() {}\n", "", "function b() {}\n"];
    assert_eq!(rules(&marked("a.ts", "", default, "")), []);
    let macros = ["#[macro_use]\nmod a;\n", "", "fn b() {}\n"];
    assert_eq!(rules(&marked("a.rs", "", macros, "")), []);
}
