#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

mod common;
use common::{FakeOllama, Workbench};

struct Session {
    server: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
}

impl Session {
    fn open(bench: &Workbench, ollama: &str) -> Self {
        let mut server = bench
            .nanna(ollama)
            .args(["mcp-serve", "--model", "gemma4:e4b"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = server.stdin.take();
        let stdout = BufReader::new(server.stdout.take().unwrap());
        let (tx, messages) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let line = line.unwrap();
                let message = serde_json::from_str(&line)
                    .unwrap_or_else(|_| panic!("not JSON-RPC on stdout: {line}"));
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        let mut session = Self {
            server,
            stdin,
            messages,
        };
        session.handshake();
        session
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn next(&self) -> Value {
        self.messages.recv_timeout(Duration::from_secs(60)).unwrap()
    }

    fn handshake(&mut self) {
        self.send(json!({"jsonrpc":"2.0","id":"server-discover-probe-1","method":"server/discover","params":{"_meta":{
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientCapabilities":{"extensions":{"io.modelcontextprotocol/tasks":{}}}}}}));
        assert_eq!(self.next()["error"]["code"], -32601);
        self.send(
            json!({"method":"initialize","params":{"protocolVersion":"2025-11-25",
            "capabilities":{"roots":{"listChanged":true},"elicitation":{"form":{},"url":{}}},
            "clientInfo":{"name":"claude-code","version":"2.1.353"}},"jsonrpc":"2.0","id":0}),
        );
        assert_eq!(self.next()["result"]["protocolVersion"], "2025-11-25");
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        self.send(json!({"method":"tools/list","params":{"_meta":{"com.anthropic/tool-search":{}}},"jsonrpc":"2.0","id":1}));
        let listed = self.next();
        let assign = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "assign_task")
            .unwrap();
        assert_eq!(assign["execution"]["taskSupport"], "optional");
    }

    fn assign(&mut self, repo: &Path) {
        self.send(json!({"method":"tools/call","params":{"name":"assign_task",
            "arguments":{"description":"add a sub function to src/lib.rs","repo_path":repo,"identity":"implementer"},
            "_meta":{"claudecode/toolUseId":"toolu_01","progressToken":2}},"jsonrpc":"2.0","id":2}));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[test]
fn claude_code_gets_the_patch_from_a_plain_assign_task_call() {
    let ollama = FakeOllama::start(Duration::ZERO);
    let bench = Workbench::new();
    let mut session = Session::open(&bench, &ollama.url);
    session.assign(&bench.repo());

    let response = loop {
        let message = session.next();
        if message["id"] == 2 {
            break message;
        }
    };
    assert!(response["result"]["isError"] != true, "{response}");
    let report: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let patch = report["changes_patch"].as_str().unwrap();
    assert!(patch.contains("+pub fn sub() {}"), "{patch}");
    assert!(!ollama.requests.lock().unwrap().is_empty());
}

#[test]
fn delegate_with_patch_prints_something_git_apply_accepts() {
    let ollama = FakeOllama::start(Duration::ZERO);
    let bench = Workbench::new();
    let repo = bench.repo().display().to_string();
    let out = bench
        .nanna(&ollama.url)
        .args([
            "delegate",
            "--identity",
            "implementer",
            "--repo-path",
            &repo,
        ])
        .args(["--audit-model", "gemma4:e4b", "--patch"])
        .args(["--description", "add a sub function to src/lib.rs"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.starts_with(b"diff --git "), "{out:?}");

    std::fs::write(bench.path("task.patch"), &out.stdout).unwrap();
    let applied = Command::new("git")
        .arg("apply")
        .arg(bench.path("task.patch"))
        .current_dir(bench.repo())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .status()
        .unwrap();
    assert!(applied.success());
    let changed = std::fs::read_to_string(bench.repo().join("src/lib.rs")).unwrap();
    assert!(changed.contains("pub fn sub()"), "{changed}");
}

#[test]
fn a_long_plain_call_reports_progress_under_the_client_token() {
    let ollama = FakeOllama::start(Duration::from_secs(12));
    let bench = Workbench::new();
    let mut session = Session::open(&bench, &ollama.url);
    session.assign(&bench.repo());

    let progress = session.next();
    assert_eq!(progress["method"], "notifications/progress", "{progress}");
    assert_eq!(progress["params"]["progressToken"], 2);
}

#[test]
fn cancelling_a_plain_call_cancels_the_task() {
    let ollama = FakeOllama::start(Duration::from_secs(20));
    let bench = Workbench::new();
    let mut session = Session::open(&bench, &ollama.url);
    session.assign(&bench.repo());
    while !ollama
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|request| request["tools"].is_array())
    {
        std::thread::sleep(Duration::from_millis(50));
    }

    session.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2,"reason":"user"}}));
    session.send(json!({"jsonrpc":"2.0","id":3,"method":"tasks/list"}));
    let mut status = Value::Null;
    for attempt in 4..40 {
        let message = session.next();
        if message["result"]["tasks"].is_array() {
            status = message["result"]["tasks"][0]["status"].clone();
            if status == "cancelled" {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            session.send(json!({"jsonrpc":"2.0","id":attempt,"method":"tasks/list"}));
        }
        assert!(message["id"] != 2, "a cancelled request was answered");
    }
    assert_eq!(status, "cancelled");
}

fn patch_of(session: &mut Session) -> String {
    let response = loop {
        let message = session.next();
        if message["id"] == 2 {
            break message;
        }
    };
    assert!(response["result"]["isError"] != true, "{response}");
    let report: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    report["changes_patch"].as_str().unwrap().to_string()
}

fn list_tasks(session: &mut Session, id: u32) -> Vec<Value> {
    session.send(json!({"jsonrpc":"2.0","id":id,"method":"tasks/list"}));
    loop {
        let message = session.next();
        if message["id"] == id {
            return message["result"]["tasks"].as_array().unwrap().clone();
        }
    }
}

#[test]
fn two_servers_on_one_state_directory_each_run_only_their_own_task() {
    let ollama = FakeOllama::start(Duration::from_secs(3));
    let bench = Workbench::new();
    let mut first = Session::open(&bench, &ollama.url);
    first.assign(&bench.repo());
    let mut second = Session::open(&bench, &ollama.url);
    assert_eq!(list_tasks(&mut second, 7), Vec::<Value>::new());
    second.assign(&bench.repo());

    for session in [&mut first, &mut second] {
        assert!(patch_of(session).contains("+pub fn sub() {}"));
        assert_eq!(list_tasks(session, 8).len(), 1);
    }
}

#[test]
fn a_restored_task_is_audited_after_the_server_answers() {
    use nanna::scheduler::{JsonlQueueStore, QueueStore, QueuedTask};

    let audit_delay = Duration::from_secs(25);
    let ollama = FakeOllama::start_slow(Duration::ZERO, audit_delay);
    let bench = Workbench::new();
    let restored = QueuedTask::new(
        "add a sub function to src/lib.rs",
        bench.repo(),
        "HEAD",
        "gemma4:e4b",
        5,
    )
    .with_identity_hint(Some("implementer".to_string()));
    JsonlQueueStore::open(&bench.path("state/queue.jsonl"))
        .unwrap()
        .insert(&restored)
        .unwrap();

    let started = std::time::Instant::now();
    let mut session = Session::open(&bench, &ollama.url);
    let tasks = list_tasks(&mut session, 7);
    assert!(started.elapsed() < audit_delay, "{:?}", started.elapsed());
    assert_eq!(tasks[0]["status"], "working", "{tasks:?}");
    let ran_tools = |ollama: &FakeOllama| {
        let requests = ollama.requests.lock().unwrap();
        requests.iter().any(|request| request["tools"].is_array())
    };
    assert!(!ran_tools(&ollama), "dispatched before the audit");

    while list_tasks(&mut session, 8)[0]["status"] == "working" {
        assert!(started.elapsed() < Duration::from_secs(120));
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(ran_tools(&ollama));
}

#[test]
fn an_unusable_scheduling_setting_stops_the_server_at_startup() {
    let bench = Workbench::new();
    let out = bench
        .nanna("http://127.0.0.1:1")
        .args(["mcp-serve", "--model", "gemma4:e4b"])
        .env("NANNA_MAX_CONCURRENT_TASKS", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
}

fn delegate_through_claude_code(task_delay: Duration) {
    let ollama = FakeOllama::start(task_delay);
    let bench = Workbench::new();
    let env: serde_json::Map<String, Value> = bench
        .env(&ollama.url)
        .into_iter()
        .map(|(key, value)| (key.to_string(), Value::String(value)))
        .collect();
    let config = bench.path("mcp.json");
    std::fs::write(
        &config,
        json!({ "mcpServers": { "nanna": {
            "command": env!("CARGO_BIN_EXE_nanna"),
            "args": ["mcp-serve", "--model", "gemma4:e4b"],
            "env": env
        }}})
        .to_string(),
    )
    .unwrap();
    let prompt = format!(
        "Call the nanna assign_task tool once with description 'add a sub function to src/lib.rs', repo_path '{}', identity 'implementer'. Reply with the changes_patch from the result verbatim.",
        bench.repo().display()
    );

    let out = Command::new("claude")
        .args(["-p", &prompt, "--mcp-config"])
        .arg(&config)
        .args([
            "--strict-mcp-config",
            "--model",
            "haiku",
            "--max-budget-usd",
            "0.5",
        ])
        .args(["--allowedTools", "mcp__nanna__assign_task"])
        .current_dir(bench.repo())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let answer = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(answer.contains("pub fn sub"), "{answer}");
    assert!(!ollama.requests.lock().unwrap().is_empty());
}

#[test]
#[ignore = "drives the installed Claude Code and spends API tokens; run with --ignored"]
fn a_real_claude_code_session_delegates_a_change() {
    delegate_through_claude_code(Duration::ZERO);
}

#[test]
#[ignore = "drives the installed Claude Code for five minutes; run with --ignored"]
fn a_real_claude_code_session_waits_out_a_slow_task() {
    delegate_through_claude_code(Duration::from_secs(150));
}
