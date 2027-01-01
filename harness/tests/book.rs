use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn book() -> PathBuf {
    repo_root().join("docs/book")
}

fn pages() -> BTreeMap<String, String> {
    let entries = std::fs::read_dir(book()).unwrap().map(|e| e.unwrap());
    let pages = entries.map(|e| {
        let text = std::fs::read_to_string(e.path()).unwrap();
        let name = e.file_name().into_string().unwrap();
        (name, text.replace("\r\n", "\n"))
    });
    pages.collect()
}

fn split_fences(text: &str) -> (String, Vec<(String, String)>) {
    let mut prose = String::new();
    let mut blocks = Vec::new();
    for (i, part) in text.split("```").enumerate() {
        if i % 2 == 0 {
            prose.push_str(part);
        } else {
            let (language, body) = part.split_once('\n').unwrap();
            blocks.push((language.to_string(), body.to_string()));
        }
    }
    (prose, blocks)
}

fn links(prose: &str) -> Vec<String> {
    let targets = prose
        .split("](")
        .skip(1)
        .filter_map(|rest| rest.split_once(')'));
    targets.map(|(target, _)| target.to_string()).collect()
}

fn slug(heading: &str) -> String {
    let kept = heading
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || " -_".contains(*c))
        .collect::<String>();
    kept.replace(' ', "-")
}

fn headings(text: &str) -> Vec<String> {
    let prose = split_fences(text).0;
    let lines = prose.lines().filter(|l| l.starts_with('#'));
    lines
        .map(|l| l.trim_start_matches('#').trim().to_string())
        .collect()
}

fn resolves(target: &str, from: &str) -> bool {
    let (file, anchor) = target.split_once('#').unwrap_or((target, ""));
    let file = if file.is_empty() { from } else { file };
    let Ok(text) = std::fs::read_to_string(book().join(file)) else {
        return book().join(file).is_dir();
    };
    anchor.is_empty() || headings(&text).iter().any(|h| slug(h) == anchor)
}

fn summary() -> Vec<(String, String)> {
    let text = &pages()["SUMMARY.md"];
    let entries = text.lines().filter_map(|l| l.split_once("]("));
    let entries = entries.map(|(title, file)| {
        let title = title.split_once('[').unwrap().1;
        (title.to_string(), file.trim_end_matches(')').to_string())
    });
    entries.collect()
}

fn commands() -> Vec<String> {
    let blocks = pages().into_values().flat_map(|text| split_fences(&text).1);
    let consoles = blocks.filter(|(language, _)| language == "console");
    let joined = consoles.map(|(_, body)| body.replace("\\\n", " "));
    let lines: Vec<String> = joined
        .flat_map(|body| body.lines().map(String::from).collect::<Vec<_>>())
        .collect();
    let typed = lines.iter().filter_map(|l| l.strip_prefix("$ "));
    let nanna = typed.filter_map(|l| {
        let words: Vec<&str> = l.split_whitespace().collect();
        let program = words.iter().position(|w| !w.contains('='))?;
        (words[program] == "nanna").then(|| words[program + 1..].join(" "))
    });
    nanna.collect()
}

fn help(path: &[&str]) -> Option<String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nanna"));
    let out = command.args(path).arg("--help").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let usage = format!("nanna{} {}", std::env::consts::EXE_SUFFIX, path.join(" "));
    (out.status.success() && text.contains(&usage)).then_some(text)
}

fn unknown_parts(command: &str) -> Vec<String> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let named = words.iter().take_while(|w| !w.starts_with('-')).count();
    let shown = (1..=named).rev().find_map(|n| help(&words[..n]));
    let complete = shown.filter(|text| !text.contains("\nCommands:"));
    let Some(known) = complete else {
        return vec![command.to_string()];
    };
    let flags = words.iter().filter(|w| w.starts_with("--"));
    let flags = flags.map(|w| w.split('=').next().unwrap());
    let known: BTreeSet<&str> = known
        .split(|c: char| !(c.is_alphanumeric() || c == '-'))
        .collect();
    let unknown = flags.filter(|flag| !known.contains(flag));
    unknown.map(|flag| format!("{flag} in {command}")).collect()
}

fn source_text(dir: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            text.push_str(&source_text(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            text.push_str(&std::fs::read_to_string(&path).unwrap());
        }
    }
    text
}

#[test]
fn every_relative_link_and_anchor_resolves() {
    let mut broken = Vec::new();
    for (name, text) in pages() {
        let targets = links(&split_fences(&text).0).into_iter();
        let relative = targets.filter(|t| !t.starts_with("https://"));
        broken.extend(relative.filter(|t| !resolves(t, &name)));
    }
    assert_eq!(broken, Vec::<String>::new());
    assert!(!resolves("no-such-page.md", "README.md"));
    assert!(!resolves("README.md#no-such-heading", "README.md"));
}

#[test]
fn the_summary_lists_every_page_by_its_title() {
    let mut pages = pages();
    pages.remove("SUMMARY.md").unwrap();
    let listed: BTreeSet<String> = summary().into_iter().map(|(_, file)| file).collect();
    let existing: BTreeSet<String> = pages.keys().cloned().collect();
    assert_eq!(listed, existing);
    let titled = summary()
        .into_iter()
        .filter(|(_, file)| file != "README.md");
    for (title, file) in titled {
        assert_eq!(headings(&pages[&file])[0], title, "{file}");
    }
}

#[test]
fn next_links_follow_the_summary() {
    let pages = pages();
    let order = summary();
    for pair in order.windows(2) {
        let (title, file) = &pair[1];
        let page = &pages[&pair[0].1];
        let last = page.trim_end().lines().last().unwrap();
        assert_eq!(last, format!("Next: [{title}]({file})"), "{}", pair[0].1);
    }
    assert!(!pages[&order.last().unwrap().1].contains("\nNext: "));
}

#[test]
fn every_command_shown_exists_with_the_flags_shown() {
    let commands = commands();
    assert!(commands.len() > 20, "{commands:?}");
    let unknown: Vec<String> = commands.iter().flat_map(|c| unknown_parts(c)).collect();
    assert_eq!(unknown, Vec::<String>::new());
    assert_eq!(unknown_parts("nosuch thing"), ["nosuch thing"]);
    assert_eq!(unknown_parts("effects nosuch"), ["effects nosuch"]);
    assert_eq!(unknown_parts("init --nope x"), ["--nope in init --nope x"]);
}

#[test]
fn every_environment_variable_named_is_read_somewhere() {
    let root = repo_root();
    let installer = std::fs::read_to_string(root.join("scripts/install.sh")).unwrap();
    let source = source_text(&root.join("harness/src")) + &installer;
    let text: String = pages().into_values().collect();
    let words = text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
    let named: BTreeSet<&str> = words
        .filter(|w| w.starts_with("NANNA_") && *w != "NANNA_")
        .collect();
    assert!(named.len() > 15, "{named:?}");
    let missing: Vec<&&str> = named.iter().filter(|w| !source.contains(**w)).collect();
    assert_eq!(missing, Vec::<&&str>::new());
}
