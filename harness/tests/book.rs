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
    (out.status.success() && text.contains(usage.trim_end())).then_some(text)
}

fn tokens(text: &str) -> BTreeSet<&str> {
    let split = text.split(|c: char| !(c.is_ascii_alphanumeric() || "-_".contains(c)));
    split.collect()
}

fn named_words(command: &str) -> Vec<&str> {
    let words = command.split_whitespace();
    words.take_while(|w| !w.starts_with('-')).collect()
}

fn is_group(help: &str) -> bool {
    help.contains("\nCommands:")
}

fn unknown_parts(command: &str) -> Vec<String> {
    let named = named_words(command);
    let shown = (1..=named.len()).rev().find_map(|n| help(&named[..n]));
    let Some(known) = shown.filter(|text| !is_group(text)) else {
        return vec![command.to_string()];
    };
    let known = tokens(&known);
    let flags = command.split_whitespace().filter(|w| w.starts_with("--"));
    let flags = flags.map(|w| w.split('=').next().unwrap());
    let unknown = flags.filter(|flag| !known.contains(flag));
    unknown.map(|flag| format!("{flag} in {command}")).collect()
}

fn unknown_mention(command: &str) -> Vec<String> {
    let whole = help(&named_words(command));
    match whole.is_some_and(|text| is_group(&text)) {
        true => Vec::new(),
        false => unknown_parts(command),
    }
}

fn code_spans(prose: &str) -> Vec<String> {
    let spans = prose.split('`').skip(1).step_by(2);
    spans.map(String::from).collect()
}

fn mentions() -> Vec<String> {
    let pages = pages();
    let prose = pages.values().map(|text| split_fences(text).0);
    let spans = prose.flat_map(|text| code_spans(&text));
    let nanna = spans.filter_map(|s| s.strip_prefix("nanna ").map(String::from));
    let table = pages["appendix-01-commands.md"].lines();
    let first = table.filter_map(|l| l.strip_prefix("| `")?.split(" |").next());
    let listed = first.flat_map(|cell| code_spans(&format!("`{cell}")));
    let all = nanna.chain(listed);
    all.filter(|m| !m.starts_with('<')).collect()
}

fn every_help(path: &[&str]) -> String {
    let text = help(path).unwrap();
    let listed = text
        .split_once("\nCommands:\n")
        .map_or("", |(_, rest)| rest.split("\n\n").next().unwrap());
    let names = listed.lines().filter_map(|l| {
        let name = l.strip_prefix("  ")?.split(' ').next()?;
        (!name.is_empty() && name != "help").then_some(name)
    });
    let below: String = names
        .map(|name| every_help(&[path, &[name]].concat()))
        .collect();
    text.clone() + &below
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
fn every_command_named_in_text_or_in_the_appendix_exists() {
    let mentions = mentions();
    assert!(mentions.len() > 30, "{mentions:?}");
    let unknown: Vec<String> = mentions.iter().flat_map(|m| unknown_mention(m)).collect();
    assert_eq!(unknown, Vec::<String>::new());
    assert_eq!(unknown_mention("hub nosuch"), ["hub nosuch"]);
}

#[test]
fn every_flag_named_in_text_belongs_to_nanna_or_its_installer() {
    let installer = std::fs::read_to_string(repo_root().join("scripts/install.sh")).unwrap();
    let help = every_help(&[]) + &installer;
    let known = tokens(&help);
    let pages = pages();
    let prose = pages.values().map(|text| split_fences(text).0);
    let spans: Vec<String> = prose.flat_map(|text| code_spans(&text)).collect();
    let flags = spans.iter().filter(|s| s.starts_with("--"));
    let flags: BTreeSet<&str> = flags.map(|s| s.split([' ', '=']).next().unwrap()).collect();
    assert!(flags.len() > 15, "{flags:?}");
    let unknown: Vec<&&str> = flags.iter().filter(|f| !known.contains(**f)).collect();
    assert_eq!(
        unknown,
        [&"--offline"],
        "only cargo's --offline is not ours"
    );
}

#[test]
fn every_environment_variable_named_is_known_to_nanna_or_its_installer() {
    let root = repo_root();
    let installer = std::fs::read_to_string(root.join("scripts/install.sh")).unwrap();
    let source = source_text(&root.join("harness/src")) + &installer;
    let text: String = pages().into_values().collect();
    let mut named = tokens(&text);
    named.retain(|w| w.starts_with("NANNA_") && *w != "NANNA_");
    assert!(named.len() > 15, "{named:?}");
    let known = tokens(&source);
    let missing: Vec<&&str> = named.difference(&known).collect();
    assert_eq!(missing, Vec::<&&str>::new());
    assert!(!known.contains("NANNA_MODE"));
}
