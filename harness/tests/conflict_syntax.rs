use harness::conflict::{definitions, enclosing_unit, parse_check, syntax_errors, Language};

struct Fixture {
    path: &'static str,
    language: Language,
    ours: &'static str,
    theirs: &'static str,
    good: &'static str,
    broken: &'static str,
    duplicated: &'static str,
    duplicate_path: &'static str,
    inner_line: usize,
    unit_name: &'static str,
    unit_lines: (usize, usize),
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        path: "src/lib.rs",
        language: Language::Rust,
        ours: "mod m {\n    fn a() {\n        1;\n    }\n}\n",
        theirs: "mod m {\n    fn b() {\n        2;\n    }\n}\n",
        good: "mod m {\n    fn a() {\n        1;\n    }\n    fn b() {\n        2;\n    }\n}\n",
        broken: "mod m {\n    fn a() {\n        1;\n    fn b() {\n        2;\n    }\n}\n",
        duplicated: "mod m {\n    fn a() {}\n    fn a() {}\n}\n",
        duplicate_path: "m::a",
        inner_line: 2,
        unit_name: "a",
        unit_lines: (2, 4),
    },
    Fixture {
        path: "pkg/mod.py",
        language: Language::Python,
        ours: "class C:\n    def a(self):\n        return 1\n",
        theirs: "class C:\n    def b(self):\n        return 2\n",
        good: "class C:\n    def a(self):\n        return 1\n\n    def b(self):\n        return 2\n",
        broken: "class C:\n    def a(self:\n        return 1\n",
        duplicated: "class C:\n    def a(self):\n        pass\n\n    def a(self):\n        pass\n",
        duplicate_path: "C::a",
        inner_line: 2,
        unit_name: "a",
        unit_lines: (2, 3),
    },
    Fixture {
        path: "web/a.ts",
        language: Language::TypeScript,
        ours: "export function a(): number {\n  return 1;\n}\n",
        theirs: "export function b(): number {\n  return 2;\n}\n",
        good: "export function a(): number {\n  return 1;\n}\nexport function b(): number {\n  return 2;\n}\n",
        broken: "export function a(): number {\n  return 1;\nexport function b(): number {\n",
        duplicated: "function a() {}\nfunction a() {}\n",
        duplicate_path: "a",
        inner_line: 1,
        unit_name: "a",
        unit_lines: (1, 3),
    },
    Fixture {
        path: "web/a.jsx",
        language: Language::JavaScript,
        ours: "const a = () => <p>1</p>;\n",
        theirs: "const b = () => <p>2</p>;\n",
        good: "const a = () => <p>1</p>;\nconst b = () => <p>2</p>;\n",
        broken: "const a = () => <p>1;\nconst b = (\n",
        duplicated: "const a = 1;\nconst a = 2;\n",
        duplicate_path: "a",
        inner_line: 0,
        unit_name: "a",
        unit_lines: (1, 1),
    },
    Fixture {
        path: "cmd/main.go",
        language: Language::Go,
        ours: "package main\n\nfunc a() int {\n\treturn 1\n}\n",
        theirs: "package main\n\nfunc b() int {\n\treturn 2\n}\n",
        good: "package main\n\nfunc a() int {\n\treturn 1\n}\n\nfunc b() int {\n\treturn 2\n}\n",
        broken: "package main\n\nfunc a() int {\n\treturn 1\n\nfunc b() int {\n",
        duplicated: "package main\n\nfunc a() {}\n\nfunc a() {}\n",
        duplicate_path: "a",
        inner_line: 3,
        unit_name: "a",
        unit_lines: (3, 5),
    },
    Fixture {
        path: "Cargo.toml",
        language: Language::Toml,
        ours: "[deps]\na = \"1\"\n",
        theirs: "[deps]\nb = \"2\"\n",
        good: "[deps]\na = \"1\"\nb = \"2\"\n",
        broken: "[deps\na = \"1\"\nb = \n",
        duplicated: "[deps]\na = \"1\"\na = \"2\"\n",
        duplicate_path: "deps::a",
        inner_line: 1,
        unit_name: "a",
        unit_lines: (2, 2),
    },
    Fixture {
        path: "package.json",
        language: Language::Json,
        ours: "{\n  \"deps\": {\n    \"a\": 1\n  }\n}\n",
        theirs: "{\n  \"deps\": {\n    \"b\": 2\n  }\n}\n",
        good: "{\n  \"deps\": {\n    \"a\": 1,\n    \"b\": 2\n  }\n}\n",
        broken: "{\n  \"deps\": {\n    \"a\": 1\n    \"b\": 2\n  }\n}\n",
        duplicated: "{\n  \"deps\": {\n    \"a\": 1,\n    \"a\": 2\n  }\n}\n",
        duplicate_path: "deps::a",
        inner_line: 2,
        unit_name: "a",
        unit_lines: (3, 3),
    },
    Fixture {
        path: "ci/a.yaml",
        language: Language::Yaml,
        ours: "jobs:\n  a:\n    run: x\n",
        theirs: "jobs:\n  b:\n    run: y\n",
        good: "jobs:\n  a:\n    run: x\n  b:\n    run: y\n",
        broken: "jobs:\n  a: [x\n  b: y\n",
        duplicated: "jobs:\n  a: 1\n  a: 2\n",
        duplicate_path: "jobs::a",
        inner_line: 2,
        unit_name: "run",
        unit_lines: (3, 3),
    },
];

#[test]
fn paths_select_the_grammar_and_anything_else_is_text() {
    for fixture in FIXTURES {
        assert_eq!(Language::from_path(fixture.path), fixture.language);
    }
    assert_eq!(Language::from_path("README.md"), Language::Markdown);
    assert_eq!(Language::from_path("a/b.tsx"), Language::Tsx);
    assert_eq!(Language::from_path("a.yml"), Language::Yaml);
    for path in ["a.c", "Makefile", "x.rs.orig", ".gitignore"] {
        assert_eq!(Language::from_path(path), Language::Text);
    }
}

#[test]
fn valid_sources_have_no_errors_and_broken_ones_do() {
    for f in FIXTURES {
        for source in [f.ours, f.theirs, f.good] {
            assert_eq!(
                syntax_errors(f.language, source),
                Some(vec![]),
                "{}: {source}",
                f.path
            );
        }
        let errors = syntax_errors(f.language, f.broken).unwrap();
        assert!(!errors.is_empty(), "{}", f.path);
    }
    assert_eq!(syntax_errors(Language::Text, "((("), None);
}

#[test]
fn the_oracle_accepts_a_correct_resolution_and_rejects_a_broken_one() {
    for f in FIXTURES {
        let good = parse_check(f.language, Some(f.ours), Some(f.theirs), f.good);
        assert!(good.checked && good.is_clean(), "{}: {good:?}", f.path);
        let bad = parse_check(f.language, Some(f.ours), Some(f.theirs), f.broken);
        assert!(!bad.new_errors.is_empty(), "{}", f.path);
    }
}

#[test]
fn errors_already_on_a_side_are_not_new() {
    for f in FIXTURES {
        let check = parse_check(f.language, Some(f.broken), Some(f.theirs), f.broken);
        assert!(check.new_errors.is_empty(), "{}: {check:?}", f.path);
    }
}

#[test]
fn a_definition_duplicated_by_the_resolution_is_flagged() {
    for f in FIXTURES {
        let check = parse_check(f.language, Some(f.ours), Some(f.theirs), f.duplicated);
        let paths: Vec<_> = check.duplicates.iter().map(|d| d.path.as_str()).collect();
        assert!(paths.contains(&f.duplicate_path), "{}: {check:?}", f.path);
        let kept = parse_check(f.language, Some(f.duplicated), Some(f.theirs), f.duplicated);
        assert!(kept.duplicates.is_empty(), "{}", f.path);
    }
}

#[test]
fn a_hunk_widens_to_its_enclosing_node() {
    for f in FIXTURES {
        let unit = enclosing_unit(f.language, f.ours, f.inner_line..f.inner_line + 1);
        assert_eq!(
            unit.name.as_deref(),
            Some(f.unit_name),
            "{}: {unit:?}",
            f.path
        );
        assert_eq!((unit.start_line, unit.end_line), f.unit_lines, "{}", f.path);
    }
}

#[test]
fn markdown_has_sections_and_duplicate_headings_are_flagged() {
    let source = "# A\n\n## B\n\ntext\n\n## C\n\nmore\n";
    let unit = enclosing_unit(Language::Markdown, source, 4..5);
    assert_eq!(unit.name.as_deref(), Some("B"));
    assert_eq!(unit.start_line, 3);
    let twice = "# A\n\n## B\n\nx\n\n## B\n\ny\n";
    let check = parse_check(Language::Markdown, Some(source), Some(source), twice);
    assert_eq!(check.duplicates[0].path, "A::B");
}

#[test]
fn text_falls_back_to_a_line_window_and_is_unchecked() {
    let source: String = (1..=30).map(|n| format!("line {n}\n")).collect();
    let unit = enclosing_unit(Language::Text, &source, 14..15);
    assert_eq!(unit.kind, "lines");
    assert_eq!((unit.start_line, unit.end_line), (10, 20));
    let check = parse_check(Language::Text, Some("a"), Some("b"), "(((");
    assert!(!check.checked && check.is_clean());
    assert!(definitions(Language::Text, &source).is_empty());
}

#[test]
fn strict_parsers_catch_what_the_grammar_tolerates() {
    let two = "{}\n{}\n";
    assert!(
        !parse_check(Language::Json, Some("{}\n"), Some("{}\n"), two)
            .new_errors
            .is_empty()
    );
    let twice = "[a]\nx = 1\n[a]\ny = 2\n";
    assert!(!parse_check(Language::Toml, Some("[a]\n"), Some("[a]\n"), twice).is_clean());
    let commented = "{\n  // c\n  \"a\": 1\n}\n";
    assert!(parse_check(Language::Json, Some(commented), Some(commented), commented).is_clean());
}

#[test]
fn repeatable_constructs_are_not_duplicates() {
    let rust = "struct A;\nimpl A { fn f(&self) {} }\nimpl A { fn g(&self) {} }\n";
    let go = "package p\n\nfunc init() {}\n\nfunc init() {}\n";
    let toml = "[[bin]]\nname = \"a\"\n\n[[bin]]\nname = \"b\"\n";
    let ts = "function f() { if (1) { const x = 1; } else { const x = 2; } }\n";
    let json = "[{\"a\": 1}, {\"a\": 2}]\n";
    let yaml = "- name: a\n- name: b\n---\nname: c\n";
    for (language, source) in [
        (Language::Rust, rust),
        (Language::Go, go),
        (Language::Toml, toml),
        (Language::TypeScript, ts),
        (Language::Json, json),
        (Language::Yaml, yaml),
    ] {
        let check = parse_check(language, Some(""), Some(""), source);
        assert!(check.duplicates.is_empty(), "{language:?}: {check:?}");
    }
}

#[test]
fn deeply_nested_input_does_not_overflow() {
    let source = format!("{}{}\n", "[".repeat(20_000), "]".repeat(20_000));
    assert!(parse_check(Language::Json, Some("[]"), Some("[]"), &source).checked);
    definitions(
        Language::Rust,
        &format!("{}{}", "mod a {".repeat(5_000), "}".repeat(5_000)),
    );
}

#[test]
fn a_unit_includes_its_attributes_comments_and_wrappers() {
    let rust = "fn x() {}\n\n/// doc\n#[test]\nfn a() {\n    1;\n}\n";
    let unit = enclosing_unit(Language::Rust, rust, 5..6);
    assert_eq!((unit.start_line, unit.end_line), (3, 7));
    let python = "@wraps\ndef a():\n    return 1\n";
    let unit = enclosing_unit(Language::Python, python, 2..3);
    assert_eq!((unit.start_line, unit.end_line), (1, 3));
    let ts = "// note\nexport const a = 1;\n";
    let unit = enclosing_unit(Language::TypeScript, ts, 1..2);
    assert_eq!((unit.start_line, unit.end_line), (1, 2));
}

#[test]
fn a_very_wide_document_is_outlined_quickly() {
    let body: Vec<String> = (0..60_000).map(|n| format!("  \"k{n}\": {n}")).collect();
    let source = format!("{{\n{}\n}}\n", body.join(",\n"));
    let started = std::time::Instant::now();
    assert_eq!(definitions(Language::Json, &source).len(), 60_000);
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}
