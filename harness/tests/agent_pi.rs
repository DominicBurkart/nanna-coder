#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod common;
use common::{FakeOllama, Workbench};

const INSTRUCTIONS: &str = r#"## Delegating to nanna

To hand a coding task to nanna, run this from the repository root, replacing the
description with the task:

nanna delegate --identity implementer --repo-path "$PWD" --patch --description "add a sub function to src/lib.rs" > task.patch

It takes minutes. Run it in the foreground and do not pass a bash timeout.
stdout is only the patch and progress goes to stderr. When it exits, read
task.patch, run `git apply --check task.patch`, apply it, then run the tests.
"#;

const MCP_CONFIG: &str = r#"{
  "mcpServers": {
    "nanna": {
      "command": "nanna",
      "args": ["mcp-serve", "--model", "gemma4:e4b"],
      "timeout": 3600,
      "exposure": "direct",
      "description": "Delegates a coding task to a local model and returns a patch"
    }
  }
}
"#;

fn delegate_line() -> &'static str {
    INSTRUCTIONS
        .lines()
        .find(|line| line.starts_with("nanna delegate "))
        .unwrap()
}

fn nanna_on_path_as_nanna(bench: &Workbench) -> String {
    let bin = bench.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let link = bin.join("nanna");
    if !link.exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_nanna"), &link).unwrap();
    }
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn git_apply(repo: &Path, patch: &Path, extra: &[&str]) -> bool {
    Command::new("git")
        .arg("apply")
        .args(extra)
        .arg(patch)
        .current_dir(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .status()
        .unwrap()
        .success()
}

fn book_page() -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/book/ch02-01-from-your-agent.md"),
    )
    .unwrap()
}

#[test]
fn the_book_shows_the_instruction_and_mcp_entry_that_were_tested() {
    let page = book_page();
    let description = "\"add a sub function to src/lib.rs\"";
    for line in INSTRUCTIONS.lines().filter(|line| !line.is_empty()) {
        let shown = line.replace(description, "\"<task>\"");
        assert!(page.contains(&shown), "missing from the book: {shown}");
    }
    assert!(page.contains(MCP_CONFIG), "the book's pi MCP entry differs");
}

#[test]
fn the_instruction_command_runs_in_a_shell_and_yields_an_applicable_patch() {
    let ollama = FakeOllama::start(Duration::ZERO);
    let bench = Workbench::new();
    let out = Command::new("sh")
        .args(["-c", delegate_line()])
        .current_dir(bench.repo())
        .envs(bench.env(&ollama.url))
        .env("NANNA_MODEL", "gemma4:e4b")
        .env("PATH", nanna_on_path_as_nanna(&bench))
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "stdout must be redirected: {out:?}");

    let patch = bench.repo().join("task.patch");
    let text = std::fs::read_to_string(&patch).unwrap();
    assert!(text.starts_with("diff --git "), "{text}");
    assert!(text.contains("+pub fn sub() {}"), "{text}");
    assert!(git_apply(&bench.repo(), &patch, &["--check"]));
    assert!(git_apply(&bench.repo(), &patch, &[]));
    let changed = std::fs::read_to_string(bench.repo().join("src/lib.rs")).unwrap();
    assert!(changed.contains("pub fn sub()"), "{changed}");
}

#[test]
fn the_instruction_patch_is_not_polluted_by_progress_output() {
    let ollama = FakeOllama::start(Duration::ZERO);
    let bench = Workbench::new();
    let out = Command::new("sh")
        .args([
            "-c",
            &delegate_line().replace("> task.patch", "2>/dev/null"),
        ])
        .current_dir(bench.repo())
        .envs(bench.env(&ollama.url))
        .env("NANNA_MODEL", "gemma4:e4b")
        .env("PATH", nanna_on_path_as_nanna(&bench))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("diff --git "), "{text}");
    assert!(text.lines().all(|line| {
        line.is_empty()
            || line.starts_with("diff ")
            || line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@")
            || line.starts_with(['+', '-', ' ', '\\'])
            || line.starts_with("new file")
            || line.starts_with("deleted file")
            || line.starts_with("old mode")
            || line.starts_with("new mode")
    }));
}

#[test]
fn the_pi_mcp_config_is_a_valid_nanna_server_entry() {
    let config: Value = serde_json::from_str(MCP_CONFIG).unwrap();
    let nanna = &config["mcpServers"]["nanna"];
    assert_eq!(nanna["command"], "nanna");
    assert_eq!(nanna["args"][0], "mcp-serve");
    assert_eq!(nanna["exposure"], "direct");
    assert!(nanna["timeout"].as_u64().unwrap() >= 3600);
    assert!(nanna["description"].is_string());
}

#[test]
fn the_instruction_names_every_flag_nanna_delegate_accepts() {
    let bench = Workbench::new();
    let out = bench
        .nanna("http://unused.invalid")
        .args(["delegate", "--help"])
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    for flag in ["--identity", "--repo-path", "--patch", "--description"] {
        assert!(delegate_line().contains(flag));
        assert!(help.contains(flag), "{flag} missing from: {help}");
    }
}

struct FakeModel {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeModel {
    fn start(
        tool: &'static str,
        arguments: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let arguments = Arc::new(arguments);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let seen = Arc::clone(&seen);
                let arguments = Arc::clone(&arguments);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    reader.read_line(&mut request_line).unwrap();
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                length = value.trim().parse().unwrap();
                            }
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    if request_line.contains("/models") {
                        let answer =
                            json!({"data": [{"id": "fake-model", "object": "model"}]}).to_string();
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                            answer.len()
                        );
                        return;
                    }
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    seen.lock().unwrap().push(request.clone());
                    let answered = request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| m["role"] == "tool");
                    let chunk = |delta: Value, finish: Value| {
                        json!({"id":"c1","object":"chat.completion.chunk","created":1,"model":"fake-model",
                            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
                    };
                    let chunks = if answered {
                        vec![
                            chunk(json!({"role":"assistant","content":"done"}), Value::Null),
                            chunk(json!({}), json!("stop")),
                        ]
                    } else {
                        vec![
                            chunk(
                                json!({"role":"assistant","content":null,"tool_calls":[{"index":0,"id":"call_1","type":"function",
                                    "function":{"name":tool,"arguments":""}}]}),
                                Value::Null,
                            ),
                            chunk(
                                json!({"tool_calls":[{"index":0,"function":{"arguments":arguments(&request).to_string()}}]}),
                                Value::Null,
                            ),
                            chunk(json!({}), json!("tool_calls")),
                        ]
                    };
                    let mut payload = String::new();
                    for chunk in chunks {
                        payload.push_str(&format!("data: {chunk}\n\n"));
                    }
                    payload.push_str("data: [DONE]\n\n");
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                });
            }
        });
        Self { url, requests }
    }

    fn system_prompt(&self) -> String {
        let requests = self.requests.lock().unwrap();
        requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "system" || m["role"] == "developer")
            .map(|m| match &m["content"] {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect()
    }

    fn tool_names(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests[0]["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .map(|t| {
                        t["function"]["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn tool_result(&self) -> String {
        let requests = self.requests.lock().unwrap();
        let last = requests.last().unwrap();
        last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "tool")
            .map(|m| m["content"].to_string())
            .unwrap_or_default()
    }
}

fn pi_binary() -> PathBuf {
    let bin = std::env::var("PI_BIN").unwrap_or_else(|_| "pi".to_string());
    let found = Command::new(&bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let bin = PathBuf::from(bin);
    assert!(
        found,
        "pi not found at {bin:?}: install @earendil-works/pi-coding-agent or set PI_BIN"
    );
    bin
}

struct PiSandbox {
    home: PathBuf,
    agent_dir: PathBuf,
}

impl PiSandbox {
    fn new(bench: &Workbench, model_url: &str) -> Self {
        let home = bench.path("pi-home");
        let agent_dir = bench.path("pi-agent");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            json!({"providers":{"fake":{"baseUrl":model_url,"api":"openai-completions","apiKey":"fake",
                "models":[{"id":"fake-model"}]}}})
            .to_string(),
        )
        .unwrap();
        Self { home, agent_dir }
    }

    fn run(&self, bench: &Workbench, ollama: &str, prompt: &str) -> std::process::Output {
        Command::new(pi_binary())
            .args([
                "-p",
                "--no-session",
                "--model",
                "fake/fake-model",
                "--no-skills",
                prompt,
            ])
            .current_dir(bench.repo())
            .envs(bench.env(ollama))
            .env("NANNA_MODEL", "gemma4:e4b")
            .env("PATH", nanna_on_path_as_nanna(bench))
            .env("HOME", &self.home)
            .env("PI_CODING_AGENT_DIR", &self.agent_dir)
            .env("PI_OFFLINE", "1")
            .env("PI_SKIP_VERSION_CHECK", "1")
            .env("PI_TELEMETRY", "0")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn bash_the_instruction_command(request: &Value) -> Value {
    let prompt = serde_json::to_string(request).unwrap();
    assert!(
        prompt.contains("nanna delegate"),
        "instructions not in the prompt"
    );
    json!({ "command": delegate_line() })
}

fn drive_pi_through_the_instructions(project_level: bool, task_delay: Duration) {
    let ollama = FakeOllama::start(task_delay);
    let bench = Workbench::new();
    let model = FakeModel::start("bash", bash_the_instruction_command);
    let pi = PiSandbox::new(&bench, &model.url);
    if project_level {
        std::fs::write(bench.repo().join("AGENTS.md"), INSTRUCTIONS).unwrap();
    } else {
        std::fs::write(pi.agent_dir.join("AGENTS.md"), INSTRUCTIONS).unwrap();
    }

    let out = pi.run(
        &bench,
        &ollama.url,
        "Delegate adding a sub function to src/lib.rs to nanna.",
    );
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("done"),
        "{out:?}"
    );

    assert!(model.system_prompt().contains(delegate_line()));
    assert!(model.tool_names().contains(&"bash".to_string()));
    let result = model.tool_result();
    assert!(!result.contains("timeout"), "{result}");

    let patch = bench.repo().join("task.patch");
    let text = std::fs::read_to_string(&patch).unwrap();
    assert!(text.starts_with("diff --git "), "{text}");
    assert!(git_apply(&bench.repo(), &patch, &[]));
    let changed = std::fs::read_to_string(bench.repo().join("src/lib.rs")).unwrap();
    assert!(changed.contains("pub fn sub()"), "{changed}");
    assert!(!ollama.requests.lock().unwrap().is_empty());
}

#[test]
#[ignore = "drives the installed pi against a scripted model; needs `pi` on PATH or PI_BIN"]
fn pi_runs_the_global_instruction_and_the_patch_lands() {
    drive_pi_through_the_instructions(false, Duration::ZERO);
}

#[test]
#[ignore = "drives the installed pi against a scripted model; needs `pi` on PATH or PI_BIN"]
fn pi_runs_the_project_instruction_and_the_patch_lands() {
    drive_pi_through_the_instructions(true, Duration::ZERO);
}

#[test]
#[ignore = "drives the installed pi through a three minute delegation; needs pi"]
fn pi_waits_out_a_delegation_longer_than_common_command_timeouts() {
    drive_pi_through_the_instructions(false, Duration::from_secs(180));
}

fn drive_pi_over_mcp(task_delay: Duration, default_timeout: bool) -> (Vec<String>, String) {
    let ollama = FakeOllama::start(task_delay);
    let bench = Workbench::new();
    let repo = bench.repo().display().to_string();
    let model = FakeModel::start(
        "mcp__nanna__assign_task",
        move |_| json!({"description":"add a sub function to src/lib.rs","repo_path":repo,"identity":"implementer"}),
    );
    let pi = PiSandbox::new(&bench, &model.url);
    let mut config: Value = serde_json::from_str(MCP_CONFIG).unwrap();
    config["mcpServers"]["nanna"]["env"] = bench
        .env(&ollama.url)
        .into_iter()
        .map(|(key, value)| (key.to_string(), Value::String(value)))
        .collect();
    if default_timeout {
        config["mcpServers"]["nanna"]
            .as_object_mut()
            .unwrap()
            .remove("timeout");
    }
    std::fs::write(pi.agent_dir.join("mcp.json"), config.to_string()).unwrap();

    let out = pi.run(
        &bench,
        &ollama.url,
        "Delegate adding a sub function to nanna.",
    );
    assert!(out.status.success(), "{out:?}");
    (model.tool_names(), model.tool_result())
}

#[test]
#[ignore = "drives the installed pi and its MCP client; needs pi"]
fn pi_reaches_nanna_over_mcp_when_configured() {
    let (names, result) = drive_pi_over_mcp(Duration::ZERO, false);
    assert!(
        names.contains(&"mcp__nanna__assign_task".to_string()),
        "{names:?}"
    );
    assert!(result.contains("+pub fn sub() {}"), "{result}");
}

#[test]
#[ignore = "drives the installed pi through a 90 second MCP call with pi's default timeout"]
fn pi_mcp_default_timeout_outcome_for_a_slow_task() {
    let (_, result) = drive_pi_over_mcp(Duration::from_secs(90), true);
    assert!(result.contains("+pub fn sub() {}"), "{result}");
}
