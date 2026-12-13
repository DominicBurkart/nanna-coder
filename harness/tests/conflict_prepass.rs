use harness::conflict::{pre_resolve, MarkedFile, PreResolution, Rule};

fn region(ours: &str, base: &str, theirs: &str) -> String {
    format!("<<<<<<< o\n{ours}||||||| b\n{base}=======\n{theirs}>>>>>>> t\n")
}

fn run(path: &str, text: &str) -> Vec<PreResolution> {
    pre_resolve(&MarkedFile::parse(path, text).unwrap())
}

fn merged(path: &str, text: &str) -> Option<(Rule, String)> {
    let file = MarkedFile::parse(path, text).unwrap();
    let found = pre_resolve(&file);
    let first = found.first()?;
    Some((
        first.rule,
        file.render(|h| found.iter().find(|r| r.id == h.id).map(|r| r.text.clone())),
    ))
}

#[test]
fn identical_sides_resolve_in_any_language() {
    let text = region("x\n", "y\n", "x\n");
    assert_eq!(
        merged("a.c", &text),
        Some((Rule::IdenticalSides, "x\n".into()))
    );
}

#[test]
fn a_side_equal_to_the_base_yields_to_the_other() {
    let text = region("y\n", "y\n", "z\n");
    assert_eq!(
        merged("a.c", &text),
        Some((Rule::OneSideUnchanged, "z\n".into()))
    );
}

#[test]
fn merge_style_only_resolves_identical_sides() {
    assert!(run(
        "a.rs",
        "<<<<<<< o\nfn a() {}\n=======\nfn b() {}\n>>>>>>> t\n"
    )
    .is_empty());
}

#[test]
fn trailing_whitespace_differences_resolve() {
    let text = region("let_x();  \n", "old();\n", "let_x();\n");
    assert_eq!(merged("a.rs", &text).unwrap().0, Rule::WhitespaceOnly);
    let text = region("old();  \n\n", "old();\n", "new();\n");
    assert_eq!(
        merged("a.rs", &text),
        Some((Rule::WhitespaceOnly, "new();\n".into()))
    );
}

#[test]
fn significant_whitespace_is_left_to_the_model() {
    assert!(run("a.py", &region("    x()\n", "y()\n", "x()\n")).is_empty());
    assert!(run("a.md", &region("a  \n", "b\n", "a\n")).is_empty());
    assert!(run("a.txt", &region("a  \n", "b\n", "a\n")).is_empty());
    assert!(run("a.yaml", &region("k: |\n  a  \n", "k: b\n", "k: |\n  a\n")).is_empty());
    let inside = format!("const S: &str = \"\n{}\";\n", region("a  \n", "b\n", "a\n"));
    assert!(run("a.rs", &inside).is_empty());
}

const ADDITIONS: &[(&str, &str, &str, &str, &str)] = &[
    ("a.rs", "", "fn a() {}\n", "#[test]\nfn b() {}\n", ""),
    ("a.rs", "mod x;\n", "mod a;\n", "mod b;\n", "mod z;\n"),
    ("a.rs", "", "use a::one;\n", "use b::two;\n", "fn f() {}\n"),
    (
        "a.py",
        "",
        "def a():\n    pass\n\n\n",
        "def b():\n    pass\n\n\n",
        "def c():\n    pass\n",
    ),
    (
        "a.py",
        "class C:\n",
        "    def a(self):\n        pass\n",
        "    def b(self):\n        pass\n",
        "",
    ),
    (
        "a.ts",
        "",
        "export function a() {}\n",
        "export interface B {}\n",
        "",
    ),
    ("a.js", "", "function a() {}\n", "class B {}\n", ""),
    (
        "a.go",
        "package p\n\n",
        "func a() {}\n\n",
        "func b() {}\n\n",
        "",
    ),
    (
        "a.toml",
        "[deps]\n",
        "a = \"1\"\n",
        "b = \"2\"\n",
        "[other]\nz = 1\n",
    ),
    ("a.toml", "", "[a]\nx = 1\n", "[b]\nx = 2\n", ""),
    (
        "a.json",
        "{\n",
        "  \"a\": 1,\n",
        "  \"b\": 2,\n",
        "  \"z\": 0\n}\n",
    ),
    (
        "a.yaml",
        "jobs:\n",
        "  a:\n    run: x\n",
        "  b:\n    run: y\n",
        "",
    ),
    ("a.md", "# T\n\n", "## A\n\none\n\n", "## B\n\ntwo\n\n", ""),
];

#[test]
fn independent_adjacent_definitions_are_joined_ours_first() {
    for (path, before, ours, theirs, after) in ADDITIONS {
        let text = format!("{before}{}{after}", region(ours, "", theirs));
        let expected = format!("{before}{ours}{theirs}{after}");
        assert_eq!(
            merged(path, &text),
            Some((Rule::IndependentAdditions, expected)),
            "{path}: {text}"
        );
    }
}

#[test]
fn unsafe_additions_are_left_to_the_model() {
    let cases: &[(&str, &str, &str, &str, &str, &str)] = &[
        (
            "same name",
            "a.rs",
            "",
            "fn a() {}\n",
            "fn a() { 1; }\n",
            "",
        ),
        (
            "name used elsewhere",
            "a.rs",
            "fn b() {}\n",
            "fn a() {}\n",
            "fn b() { 1; }\n",
            "",
        ),
        (
            "statements",
            "a.rs",
            "fn f() {\n",
            "    x();\n",
            "    y();\n",
            "}\n",
        ),
        (
            "fragments",
            "a.rs",
            "",
            "fn a() {\n    1;\n",
            "fn b() {\n    2;\n",
            "}\n",
        ),
        (
            "list entries",
            "a.json",
            "[\n",
            "  1,\n",
            "  2,\n",
            "  3\n]\n",
        ),
        (
            "missing comma",
            "a.json",
            "{\n",
            "  \"a\": 1\n",
            "  \"b\": 2\n",
            "}\n",
        ),
        (
            "keys captured by a table",
            "a.toml",
            "[t]\n",
            "[a]\nx = 1\n",
            "y = 2\n",
            "",
        ),
        (
            "trailing keys move table",
            "a.toml",
            "[t]\n",
            "[a]\nx = 1\n",
            "[b]\ny = 2\n",
            "z = 3\n",
        ),
        ("unknown language", "a.c", "", "int a;\n", "int b;\n", ""),
        (
            "macro order",
            "a.rs",
            "",
            "macro_rules! a { () => {} }\n",
            "fn b() { a!() }\n",
            "",
        ),
        (
            "macro_use",
            "a.rs",
            "",
            "#[macro_use]\nmod a;\n",
            "mod b;\n",
            "",
        ),
        (
            "inner attribute",
            "a.rs",
            "",
            "#![no_std]\nfn a() {}\n",
            "fn b() {}\n",
            "",
        ),
        (
            "glob import",
            "a.rs",
            "",
            "use a::*;\n",
            "use b::two;\n",
            "",
        ),
        (
            "same import",
            "a.rs",
            "",
            "use a::two;\n",
            "use b::two;\n",
            "",
        ),
        (
            "module side effects",
            "a.js",
            "",
            "const a = start();\n",
            "const b = stop();\n",
            "",
        ),
        (
            "decorators",
            "a.py",
            "",
            "@register\ndef a():\n    pass\n",
            "def b():\n    pass\n",
            "",
        ),
        (
            "dangling attribute",
            "a.rs",
            "",
            "fn a() {}\n#[test]\n",
            "fn b() {}\n",
            "fn c() {}\n",
        ),
        ("list items", "a.md", "# T\n\n", "- a\n", "- b\n", ""),
    ];
    for (why, path, before, ours, theirs, after) in cases {
        let text = format!("{before}{}{after}", region(ours, "", theirs));
        assert_eq!(run(path, &text), vec![], "{why}");
    }
}

#[test]
fn two_regions_that_would_define_one_name_twice_are_left() {
    let text = format!(
        "{}fn mid() {{}}\n{}",
        region("fn a() {}\n", "", "fn b() {}\n"),
        region("fn c() {}\n", "", "fn a() {}\n"),
    );
    assert_eq!(run("a.rs", &text), vec![]);
}
