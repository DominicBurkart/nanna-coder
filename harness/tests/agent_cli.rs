use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

const PYTHON_STACK: &str = r#"
[stack]
language = "python"
package_manager = "pip"
build_system = "setuptools"
detect = ["pyproject.toml", "setup.py"]
source_globs = ["**/*.py"]
test_globs = ["tests/**"]
"#;

const PROMPT: &str = "Make greet return \"hello\" instead of \"hi\".";

struct FakeOllama {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

fn serve(replies: Vec<Value>, delay: Duration) -> FakeOllama {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        let mut replies = replies.into_iter();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            let mut path = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if path.is_empty() {
                    path = line.clone();
                }
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let (status, reply) = if path.contains("/api/chat") {
                seen.lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                std::thread::sleep(delay);
                match replies.next() {
                    Some(reply) if reply == json!("fail") => {
                        ("503 Service Unavailable", json!({"error": "busy"}))
                    }
                    Some(reply) => ("200 OK", reply),
                    None => ("500 Internal Server Error", json!({"error": "no more"})),
                }
            } else {
                ("404 Not Found", json!({"error": "unknown"}))
            };
            let text = reply.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    FakeOllama { url, requests }
}

fn says(content: &str, calls: Value) -> Value {
    json!({
        "model": "fake",
        "message": {"role": "assistant", "content": content, "tool_calls": calls},
        "done": true,
        "prompt_eval_count": 11,
        "eval_count": 7
    })
}

fn calls(name: &str, arguments: Value) -> Value {
    says(
        "",
        json!([{"function": {"name": name, "arguments": arguments}}]),
    )
}

fn git(dir: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for var in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        command.env_remove(var);
    }
    let status = command
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(status.status.success(), "git {args:?}: {status:?}");
}

fn python_repo() -> TempDir {
    let repo = TempDir::new().unwrap();
    let stacks = repo.path().join(".nanna/plugins/stacks");
    std::fs::create_dir_all(&stacks).unwrap();
    std::fs::write(stacks.join("python.toml"), PYTHON_STACK).unwrap();
    std::fs::write(
        repo.path().join("setup.py"),
        "from setuptools import setup\n",
    )
    .unwrap();
    std::fs::write(
        repo.path().join("greet.py"),
        "def greet():\n    return \"hi\"\n",
    )
    .unwrap();
    git(repo.path(), &["init", "-q"]);
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "base"]);
    repo
}

fn agent(repo: &Path, server: &str, out: &Path, extra: &[&str]) -> Output {
    let home = TempDir::new().unwrap();
    let mut command = command(repo, server, out, home.path());
    command.arg("--tools").args(extra);
    command.output().unwrap()
}

fn command(repo: &Path, server: &str, out: &Path, home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nanna"));
    command
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("NANNA_CONFIG_DIR")
        .env_remove("NANNA_NUM_CTX")
        .env_remove("NANNA_MODEL_TIMEOUT_SECS")
        .env("NANNA_MAX_INACTIVITY_SECS", "0")
        .args(["agent", "--no-ensure-pod", "--model", "fake"])
        .args(["--prompt", PROMPT])
        .args(["--ollama-url", server])
        .arg("--work-dir")
        .arg(repo)
        .arg("--output-json")
        .arg(out.join("report.json"))
        .arg("--transcript-jsonl")
        .arg(out.join("transcript.jsonl"));
    command
}

fn report(out: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(out.join("report.json")).unwrap()).unwrap()
}

fn events(out: &Path) -> Vec<Value> {
    std::fs::read_to_string(out.join("transcript.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn edit_greet() -> Value {
    calls(
        "replace",
        json!({"path": "greet.py", "old": "\"hi\"", "new": "\"hello\""}),
    )
}

#[test]
fn a_python_checkout_gets_a_diff_with_core_tools_only_and_a_full_report() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();
    let server = serve(
        vec![
            edit_greet(),
            calls(
                "finish",
                json!({"summary": "greet returns hello", "files_changed": ["greet.py"]}),
            ),
        ],
        Duration::ZERO,
    );

    let output = agent(repo.path(), &server.url, out.path(), &[]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("greet.py")).unwrap(),
        "def greet():\n    return \"hello\"\n"
    );

    let requests = server.requests.lock().unwrap();
    let first = &requests[0];
    let messages = first["messages"].as_array().unwrap();
    let asked: Vec<&Value> = messages
        .iter()
        .filter(|message| message["content"].as_str().unwrap_or("").contains(PROMPT))
        .collect();
    assert_eq!(asked.len(), 1, "{messages:?}");
    assert_eq!(asked[0]["role"], "user");
    let offered: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        offered,
        [
            "finish",
            "grep",
            "list_directory",
            "read_file",
            "replace",
            "write_file"
        ]
    );
    assert_eq!(first["options"]["num_ctx"], 16384);
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.contains("python repository") || system.contains("## Capabilities"));

    let report = report(out.path());
    assert_eq!(report["schema_version"], 2);
    assert_eq!(report["task_completed"], true);
    assert_eq!(report["terminal_reason"], "completed");
    assert_eq!(report["infrastructure_failure"], false);
    assert_eq!(report["final_state"], "Completed");
    assert_eq!(report["result_summary"], "greet returns hello");
    assert_eq!(report["iterations"], 2);
    assert_eq!(report["model"], "fake");
    assert_eq!(report["token_usage"]["prompt_tokens"], 22);
    assert!(report["wall_time_ms"].is_u64());
    assert_eq!(report["limits"]["max_iterations"], 100);
    assert!(report["limits"]["max_inactivity_secs"].is_null());
    assert!(report["limits"]["max_wall_clock_secs"].is_null());
    assert!(report["limits"]["context_budget_chars"].as_u64().unwrap() > 30_000);
    assert_eq!(report["tool_calls"][0]["tool_name"], "replace");
    assert_eq!(report["tool_calls"][0]["seq"], 0);
    assert_eq!(report["tool_calls"][0]["ok"], true);
    assert_eq!(report["tool_calls"][1]["seq"], 1);
    assert_eq!(report["effects_audit"]["verdict"], "pass");

    let names: Vec<String> = events(out.path())
        .iter()
        .map(|event| event["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "run_start",
            "model_response",
            "tool_call",
            "model_response",
            "tool_call",
            "run_end"
        ]
    );
    assert_eq!(events(out.path())[0]["prompt"], PROMPT);
}

#[test]
fn a_wall_clock_timeout_still_writes_the_report_and_keeps_the_edit() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();
    let server = serve(
        vec![
            edit_greet(),
            calls("read_file", json!({"path": "greet.py"})),
        ],
        Duration::from_millis(1500),
    );

    let output = agent(
        repo.path(),
        &server.url,
        out.path(),
        &["--max-wall-clock-secs", "2"],
    );

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report = report(out.path());
    assert_eq!(report["terminal_reason"], "wall_clock_exceeded");
    assert_eq!(report["task_completed"], false);
    assert_eq!(report["infrastructure_failure"], false);
    assert_eq!(report["limits"]["max_wall_clock_secs"], 2);
    assert_eq!(report["tool_calls"].as_array().unwrap().len(), 1);
    assert!(std::fs::read_to_string(repo.path().join("greet.py"))
        .unwrap()
        .contains("hello"));
    assert_eq!(events(out.path()).last().unwrap()["event"], "run_end");
}

#[test]
fn an_unreachable_model_is_an_infrastructure_failure_with_a_report() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();

    let output = agent(
        repo.path(),
        "http://127.0.0.1:9",
        out.path(),
        &["--model-connection-retries", "0"],
    );

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report = report(out.path());
    assert_eq!(report["limits"]["model_connection_retries"], 0);
    assert_eq!(report["terminal_reason"], "model_unreachable");
    assert_eq!(report["infrastructure_failure"], true);
    assert_eq!(report["final_state"], "Failed");
    assert!(!report["error_detail"].as_str().unwrap().is_empty());
}

#[test]
fn a_bad_setting_is_a_setup_error_with_a_report() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();

    let output = agent(
        repo.path(),
        "http://127.0.0.1:9",
        out.path(),
        &["--model-timeout-secs", "1"],
    );

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report = report(out.path());
    assert_eq!(report["terminal_reason"], "setup_error");
    assert_eq!(report["infrastructure_failure"], true);
    assert!(report["error_detail"]
        .as_str()
        .unwrap()
        .contains("NANNA_MODEL_TIMEOUT_SECS"));
    assert_eq!(report["limits"]["max_iterations"], 100);
    assert!(report["limits"]["context_budget_chars"].is_null());
    assert_eq!(events(out.path()).last().unwrap()["event"], "run_end");
}

#[test]
fn a_malformed_repo_policy_is_a_setup_error() {
    let repo = python_repo();
    std::fs::write(repo.path().join(".nanna/policy.toml"), "solo = \"maybe\"\n").unwrap();
    let out = TempDir::new().unwrap();

    let output = agent(repo.path(), "http://127.0.0.1:9", out.path(), &[]);

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report = report(out.path());
    assert_eq!(report["terminal_reason"], "setup_error");
    assert!(report["error_detail"].as_str().unwrap().contains("policy"));
}

#[test]
fn a_report_that_cannot_be_written_exits_non_zero() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();
    std::fs::create_dir(out.path().join("report.json")).unwrap();

    let output = agent(
        repo.path(),
        "http://127.0.0.1:9",
        out.path(),
        &["--model-connection-retries", "0"],
    );

    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn sigterm_writes_an_interrupted_report_and_keeps_the_edit() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let server = serve(
        vec![
            edit_greet(),
            calls("read_file", json!({"path": "greet.py"})),
        ],
        Duration::from_millis(1500),
    );
    let mut command = command(repo.path(), &server.url, out.path(), home.path());
    let child = command
        .arg("--tools")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..600 {
        if server.requests.lock().unwrap().len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());

    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report = report(out.path());
    assert_eq!(report["terminal_reason"], "interrupted");
    assert_eq!(report["infrastructure_failure"], true);
    assert!(report["error_detail"].as_str().unwrap().contains("SIGTERM"));
    assert_eq!(report["tool_calls"].as_array().unwrap().len(), 1);
    assert_eq!(events(out.path()).last().unwrap()["event"], "run_end");
    assert!(std::fs::read_to_string(repo.path().join("greet.py"))
        .unwrap()
        .contains("hello"));
}

#[test]
fn a_failed_request_is_retried_and_recorded() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();
    let server = serve(
        vec![
            json!("fail"),
            edit_greet(),
            calls(
                "finish",
                json!({"summary": "done", "files_changed": ["greet.py"]}),
            ),
        ],
        Duration::ZERO,
    );

    let output = agent(repo.path(), &server.url, out.path(), &[]);

    assert!(output.status.success(), "{output:?}");
    let report = report(out.path());
    assert_eq!(report["terminal_reason"], "completed");
    assert_eq!(report["iterations"], 2);
    assert_eq!(report["limits"]["model_retries"], 3);
    assert_eq!(report["limits"]["model_connection_retries"], 10);
    assert_eq!(report["limits"]["model_timeout_secs"], 300);
    assert!(events(out.path())
        .iter()
        .any(|event| event["event"] == "model_retry"));
}

#[test]
fn without_tools_the_report_has_limits_and_the_transcript_has_the_exchange() {
    let repo = python_repo();
    let out = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let server = serve(vec![says("an answer", Value::Null)], Duration::ZERO);

    let output = command(repo.path(), &server.url, out.path(), home.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let report = report(out.path());
    assert_eq!(report["terminal_reason"], "completed");
    assert_eq!(report["limits"]["max_iterations"], 100);
    assert_eq!(report["limits"]["model_timeout_secs"], 300);
    let names: Vec<String> = events(out.path())
        .iter()
        .map(|event| event["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["run_start", "model_response", "run_end"]);
}

#[test]
fn the_prompt_asks_only_for_what_is_possible_and_names_the_protected_paths() {
    let repo = python_repo();
    std::fs::write(
        repo.path().join("AGENTS.md"),
        "Follow the style guide.\n".repeat(2_000),
    )
    .unwrap();
    let out = TempDir::new().unwrap();
    let server = serve(vec![says("CANNOT: no", Value::Null)], Duration::ZERO);

    let output = agent(repo.path(), &server.url, out.path(), &[]);

    assert!(output.status.success(), "{output:?}");
    let requests = server.requests.lock().unwrap();
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("No build or test tools are available"),
        "{system}"
    );
    assert!(!system.contains("add or update tests"));
    assert!(!system.to_lowercase().contains("respond with a summary"));
    assert!(system.contains(".git/**"));
    assert!(system.contains(".nanna/**"));
    assert!(system.contains("Follow the style guide."));
    let budget = report(out.path())["limits"]["context_budget_chars"]
        .as_u64()
        .unwrap() as usize;
    assert!(system.chars().count() < budget / 2, "{}", system.len());
}
