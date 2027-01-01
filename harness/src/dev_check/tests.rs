use super::*;
use proptest::prelude::*;

const ID: &str = "0123456789abcdef0123456789abcdef";

fn wrapper_grammar() -> regex::Regex {
    let installer = include_str!("../../../scripts/install.sh");
    let line = installer
        .lines()
        .find(|line| line.trim_start().starts_with("local request='"))
        .unwrap();
    regex::Regex::new(line.split('\'').nth(1).unwrap()).unwrap()
}

#[test]
fn absent_fields_are_dashes() {
    let line = request_line(ID, CargoVerb::Check, None, None).unwrap();
    assert_eq!(line, format!("{ID} cargo-check - -\n"));
    let line = request_line(ID, CargoVerb::BuildRelease, Some("a-b"), None).unwrap();
    assert_eq!(line, format!("{ID} cargo-build-release a-b -\n"));
}

#[test]
fn the_longest_request_fits_one_read_of_the_wrapper() {
    let package = "p".repeat(MAX_PACKAGE_LEN);
    let filter = "f".repeat(MAX_FILTER_LEN);
    let verb = CargoVerb::BuildRelease;
    let line = request_line(ID, verb, Some(&package), Some(&filter)).unwrap();
    assert!(line.len() < 256, "{}", line.len());
    assert!(wrapper_grammar().is_match(line.trim_end()));
    let package = "p".repeat(MAX_PACKAGE_LEN + 1);
    let refused = request_line(ID, verb, Some(&package), None);
    assert_eq!(refused, Err(DevCheckError::Package(package)));
    let filter = "f".repeat(MAX_FILTER_LEN + 1);
    let refused = request_line(ID, verb, None, Some(&filter));
    assert_eq!(refused, Err(DevCheckError::Filter(filter)));
}

#[test]
fn a_refused_name_is_an_argument_error_and_anything_else_is_not() {
    let refused = ToolError::from(DevCheckError::Package("-x".to_string()));
    assert!(matches!(refused, ToolError::InvalidArguments { .. }));
    let refused = ToolError::from(DevCheckError::Filter("-x".to_string()));
    assert!(matches!(refused, ToolError::InvalidArguments { .. }));
    let failed = ToolError::from(DevCheckError::Reply);
    assert!(matches!(failed, ToolError::ExecutionFailed { .. }));
}

#[test]
fn a_reply_carries_the_exit_code_and_output() {
    let run = parse_reply(b"exit 101\nerror[E0308]\nmore\n").unwrap();
    assert_eq!(run.exit_code, 101);
    assert_eq!(run.output, "error[E0308]\nmore\n");
    for bad in ["", "exit 1", "exit x\n", "1\n", "exit 99999999999\n"] {
        assert_eq!(parse_reply(bad.as_bytes()), Err(DevCheckError::Reply));
    }
    let refused = parse_reply(b"exit 125\nno such image");
    let message = "no such image".to_string();
    assert_eq!(refused, Err(DevCheckError::NotStarted(message)));
}

fn environment(values: [Option<&'static str>; 3]) -> Option<HostChecks> {
    let keys = [COMMIT_ENV, CHANNEL_ENV, WORKTREE_ENV];
    HostChecks::from_env(&|key| {
        let at = keys.iter().position(|known| *known == key)?;
        values[at].map(OsString::from)
    })
}

#[test]
fn only_a_complete_environment_is_served() {
    assert_eq!(environment([None, Some("/c"), Some("/w")]), None);
    let none = Some(HostChecks::default());
    assert_eq!(environment([Some(""), Some("/c"), Some("/w")]), none);
    assert_eq!(environment([Some("abc"), None, Some("/w")]), none);
    assert_eq!(environment([Some("abc"), Some("/c"), Some("")]), none);
    let all = environment([Some("abc"), Some("/c"), Some("/w")]).unwrap();
    let check = all.served().unwrap();
    assert_eq!(*check, DevCheck::new("/c", "/w", "abc"));
    assert_eq!(check.worktree(), Path::new("/w"));
    assert_eq!(check.commit(), "abc");
}

fn cargo_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("Cargo.toml"), "[workspace]\n").unwrap();
    root
}

fn offered(root: &Path, tools: &[&str], paths: &str) -> Vec<String> {
    let mut card = crate::identity::example();
    card.scope.tools = tools.iter().map(|tool| tool.parse().unwrap()).collect();
    card.scope.max_effect = EffectClass::Workspace;
    card.scope.paths = vec![paths.to_string()];
    card.scope.read_paths = None;
    let mut registry = ToolRegistry::new();
    let check = Arc::new(DevCheck::new("/c", "/w", "abc"));
    register(&mut registry, root, &check);
    let registry = registry.scoped_for(&card);
    let definitions = registry.get_definitions();
    let mut names: Vec<String> = definitions.into_iter().map(|d| d.function.name).collect();
    names.sort();
    names
}

#[test]
fn a_card_gets_the_cargo_tools_the_host_serves_and_no_others() {
    let root = cargo_root();
    let served = ["cargo_build", "cargo_check", "cargo_test"];
    let listed = ["cargo_*", "run_command", "run_checks", "trunk_build"];
    assert_eq!(offered(root.path(), &listed, "**"), served);
    assert_eq!(offered(root.path(), &["cargo_test"], "**"), ["cargo_test"]);
    assert!(offered(root.path(), &listed, "src/**").is_empty());
    let elsewhere = tempfile::tempdir().unwrap();
    assert!(offered(elsewhere.path(), &listed, "**").is_empty());
}

#[test]
fn each_tool_describes_only_the_arguments_it_takes() {
    let check = Arc::new(DevCheck::new("/c", "/w", "abc"));
    for (verb, name, extra) in [
        (CargoVerb::Check, "cargo_check", None),
        (CargoVerb::Build, "cargo_build", Some("release")),
        (CargoVerb::Test, "cargo_test", Some("test_filter")),
    ] {
        let check = Arc::clone(&check);
        let tool = HostCargoTool { check, verb };
        assert_eq!(tool.name(), name);
        assert_eq!(tool.effect_class(), EffectClass::Workspace);
        let function = tool.definition().function;
        assert_eq!(function.name, name);
        assert!(function.description.contains("discarded"));
        let properties = function.parameters.properties.unwrap();
        assert!(properties.contains_key("package"));
        assert_eq!(properties.len(), 1 + usize::from(extra.is_some()));
        assert!(extra.is_none_or(|key| properties.contains_key(key)));
    }
}

proptest! {
    #[test]
    fn the_wrapper_accepts_exactly_the_requests_the_client_sends(
        package in "\\PC{0,70}|[a-z\\-\n ]{0,12}|[A-Za-z0-9_-]{1,64}",
        filter in "\\PC{0,20}|[a-z:\\- ]{0,12}|[A-Za-z0-9_:]{1,100}",
    ) {
        let grammar = wrapper_grammar();
        let sent = request_line(ID, CargoVerb::Test, Some(&package), Some(&filter));
        let raw = format!("{ID} cargo-test {package} {filter}");
        prop_assert_eq!(sent.is_ok(), grammar.is_match(&raw));
        if let Ok(line) = sent {
            prop_assert_eq!(line.matches('\n').count(), 1);
            prop_assert_eq!(line.split(' ').count(), 4);
            prop_assert!(package == "-" || !package.starts_with('-'));
            prop_assert!(filter == "-" || !filter.starts_with('-'));
        }
    }

    #[test]
    fn replies_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
        let _ = parse_reply(&bytes);
    }
}

#[cfg(unix)]
mod channel {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn fifo(dir: &Path) {
        let path = dir.join(REQUESTS);
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.unwrap().success());
    }

    fn served(dir: &Path, reply: &'static str) -> std::thread::JoinHandle<String> {
        fifo(dir);
        let mut options = std::fs::OpenOptions::new();
        let pipe = options.read(true).write(true).open(dir.join(REQUESTS));
        let pipe = pipe.unwrap();
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(pipe).read_line(&mut line).unwrap();
            let (id, rest) = line.split_once(' ').unwrap();
            std::fs::write(dir.join("part"), reply).unwrap();
            std::fs::rename(dir.join("part"), dir.join(format!("reply-{id}"))).unwrap();
            rest.to_string()
        })
    }

    fn tool(dir: &Path, verb: CargoVerb) -> HostCargoTool {
        let check = Arc::new(DevCheck::new(dir, "/w", "abc"));
        HostCargoTool { check, verb }
    }

    #[tokio::test]
    async fn each_tool_sends_its_arguments_and_returns_the_result() {
        for (verb, args, sent) in [
            (
                CargoVerb::Check,
                json!({"package": "demo"}),
                "cargo-check demo -\n",
            ),
            (CargoVerb::Build, json!({}), "cargo-build - -\n"),
            (
                CargoVerb::Build,
                json!({"release": "true"}),
                "cargo-build-release - -\n",
            ),
            (
                CargoVerb::Test,
                json!({"test_filter": "a::b", "release": "true"}),
                "cargo-test - a::b\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let host = served(dir.path(), "exit 101\nerror[E0308]\n");
            let result = tool(dir.path(), verb).execute(args).await.unwrap();
            assert_eq!(host.join().unwrap(), sent);
            assert_eq!(result["success"], false);
            assert_eq!(result["exit_code"], 101);
            assert_eq!(result["output"], "error[E0308]\n");
            assert!(result.get("note").is_none());
            let left = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(left, 1);
        }
    }

    #[tokio::test]
    async fn a_run_stopped_by_a_limit_says_so() {
        for reply in ["exit 137\n", "exit 255\n"] {
            let dir = tempfile::tempdir().unwrap();
            let host = served(dir.path(), reply);
            let run = tool(dir.path(), CargoVerb::Test).execute(json!({})).await;
            host.join().unwrap();
            let note = run.unwrap()["note"].to_string();
            assert!(note.contains("limit"), "{note}");
        }
    }

    #[tokio::test]
    async fn a_hostile_package_name_is_never_sent() {
        let dir = tempfile::tempdir().unwrap();
        let args = json!({"package": "x --config=net.git-fetch-with-cli=true"});
        let run = tool(dir.path(), CargoVerb::Check).execute(args).await;
        let refused = run.unwrap_err();
        assert!(matches!(refused, ToolError::InvalidArguments { .. }));
    }

    #[test]
    fn an_absent_host_is_an_error_and_not_a_hang() {
        let dir = tempfile::tempdir().unwrap();
        let check = DevCheck::new(dir.path(), "/w", "abc");
        let check = check.with_grace(Duration::from_millis(120));
        let deadline = Duration::from_secs(10);
        let run = check.run(CargoVerb::Check, None, None, deadline);
        assert!(matches!(run, Err(DevCheckError::Unavailable(_))), "{run:?}");
        fifo(dir.path());
        let run = check.run(CargoVerb::Check, None, None, deadline);
        assert!(matches!(run, Err(DevCheckError::Unavailable(_))), "{run:?}");
    }

    #[test]
    fn a_host_that_starts_after_the_first_request_still_answers() {
        let dir = tempfile::tempdir().unwrap();
        let channel = dir.path().to_path_buf();
        let asking = std::thread::spawn(move || {
            let check = DevCheck::new(channel, "/w", "abc");
            check.run(CargoVerb::Check, None, None, Duration::from_secs(30))
        });
        std::thread::sleep(Duration::from_millis(200));
        let host = served(dir.path(), "exit 0\n");
        assert_eq!(asking.join().unwrap().unwrap().exit_code, 0);
        assert_eq!(host.join().unwrap(), "cargo-check - -\n");
    }

    #[test]
    fn a_silent_host_hits_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(REQUESTS), "").unwrap();
        let deadline = Duration::from_millis(120);
        let check = DevCheck::new(dir.path(), "/w", "abc");
        let run = check.run(CargoVerb::Check, None, None, deadline);
        assert_eq!(run, Err(DevCheckError::Deadline(deadline)));
    }
}
