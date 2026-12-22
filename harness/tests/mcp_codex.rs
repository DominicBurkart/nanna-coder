#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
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
        self.send(json!({"jsonrpc":"2.0","id":0,"method":"server/discover","params":{"_meta":{
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientInfo":{"name":"codex-mcp-client","title":"Codex","version":"0.179.0"},
            "io.modelcontextprotocol/clientCapabilities":{
                "experimental":{"codex/auth-change":{}},
                "extensions":{"codex/connection-lease":{}},
                "elicitation":{"form":{},"url":{}}}}}}));
        assert_eq!(self.next()["error"]["code"], -32601);
        self.send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18",
            "capabilities":{"experimental":{"codex/auth-change":{}},
                "extensions":{"codex/connection-lease":{}},"elicitation":{"form":{},"url":{}}},
            "clientInfo":{"name":"codex-mcp-client","title":"Codex","version":"0.179.0"}}}),
        );
        let initialized = self.next();
        assert_eq!(initialized["id"], 1);
        assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    }

    fn list_tools(&mut self) -> Vec<Value> {
        self.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"progressToken":0}}}));
        let listed = self.next();
        assert_eq!(listed["id"], 2);
        listed["result"]["tools"].as_array().unwrap().clone()
    }

    fn assign(&mut self, repo: &Path) {
        self.send(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "_meta":{"callId":"call_1","itemId":"item_1","progressToken":1,
                "sessionId":"s","threadId":"s","windowId":"s:0",
                "x-codex-turn-metadata":{"model":"gpt-5","sandbox":"none","codex_version":"0.179.0"}},
            "name":"assign_task",
            "arguments":{"description":"add a sub function to src/lib.rs","repo_path":repo,"identity":"implementer"}}}));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn answer_to_call(session: &Session) -> Value {
    loop {
        let message = session.next();
        if message["id"] == 3 {
            return message;
        }
    }
}

#[test]
fn codex_handshake_is_accepted_and_assign_task_is_listed_for_it() {
    let ollama = FakeOllama::start(Duration::ZERO);
    let bench = Workbench::new();
    let mut session = Session::open(&bench, &ollama.url);
    let tools = session.list_tools();
    let assign = tools
        .iter()
        .find(|tool| tool["name"] == "assign_task")
        .unwrap();
    assert_eq!(assign["execution"]["taskSupport"], "optional");
    assert_eq!(assign["inputSchema"]["type"], "object");
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        assert!(
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{name}"
        );
    }
}

#[test]
fn codex_gets_the_patch_from_a_plain_assign_task_call() {
    let ollama = FakeOllama::start(Duration::ZERO);
    let bench = Workbench::new();
    let mut session = Session::open(&bench, &ollama.url);
    session.list_tools();
    session.assign(&bench.repo());

    let response = answer_to_call(&session);
    assert!(response["result"]["isError"] != true, "{response}");
    assert_eq!(response["result"]["content"][0]["type"], "text");
    let report: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let patch = report["changes_patch"].as_str().unwrap();
    assert!(patch.contains("+pub fn sub() {}"), "{patch}");
    assert!(!ollama.requests.lock().unwrap().is_empty());
}

#[test]
fn a_long_call_reports_progress_under_the_token_codex_sent() {
    let ollama = FakeOllama::start(Duration::from_secs(12));
    let bench = Workbench::new();
    let mut session = Session::open(&bench, &ollama.url);
    session.list_tools();
    session.assign(&bench.repo());

    let progress = session.next();
    assert_eq!(progress["method"], "notifications/progress", "{progress}");
    assert_eq!(progress["params"]["progressToken"], 1);
}

#[test]
fn codex_cancelling_a_timed_out_call_cancels_the_task() {
    let ollama = FakeOllama::start(Duration::from_secs(20));
    let bench = Workbench::new();
    let mut session = Session::open(&bench, &ollama.url);
    session.list_tools();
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

    session.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":3,"reason":"MCP request cancelled by caller"}}));
    session.send(json!({"jsonrpc":"2.0","id":4,"method":"tasks/list"}));
    let mut status = Value::Null;
    for attempt in 5..40 {
        let message = session.next();
        if message["result"]["tasks"].is_array() {
            status = message["result"]["tasks"][0]["status"].clone();
            if status == "cancelled" {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            session.send(json!({"jsonrpc":"2.0","id":attempt,"method":"tasks/list"}));
        }
        assert!(message["id"] != 3, "a cancelled request was answered");
    }
    assert_eq!(status, "cancelled");
}

struct FakeResponses {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

fn find_assign_task(tools: &[Value], namespace: Option<&str>) -> Option<(Option<String>, String)> {
    for tool in tools {
        if tool["type"] == "namespace" {
            let inner = tool["tools"].as_array().cloned().unwrap_or_default();
            if let Some(found) = find_assign_task(&inner, tool["name"].as_str()) {
                return Some(found);
            }
        } else if tool["name"]
            .as_str()
            .is_some_and(|n| n.contains("assign_task"))
        {
            return Some((
                namespace.map(str::to_string),
                tool["name"].as_str().unwrap().to_string(),
            ));
        }
    }
    None
}

fn responses_events(request: &Value, repo: &Path) -> Vec<Value> {
    let input = request["input"].as_array().cloned().unwrap_or_default();
    let answered = input
        .iter()
        .any(|item| item["type"] == "function_call_output");
    let tools = request["tools"].as_array().cloned().unwrap_or_default();
    let item = match (answered, find_assign_task(&tools, None)) {
        (false, Some((namespace, name))) => {
            let mut call = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":name,
                "arguments": json!({"description":"add a sub function to src/lib.rs",
                    "repo_path":repo,"identity":"implementer"}).to_string()});
            if let Some(namespace) = namespace {
                call["namespace"] = json!(namespace);
            }
            call
        }
        _ => json!({"type":"message","id":"msg_1","role":"assistant",
            "content":[{"type":"output_text","text":"all done"}]}),
    };
    vec![
        json!({"type":"response.created","response":{"id":"resp_1"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"resp_1","usage":{
            "input_tokens":1,"input_tokens_details":null,
            "output_tokens":1,"output_tokens_details":null,"total_tokens":2}}}),
    ]
}

impl FakeResponses {
    fn start(repo: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let seen = Arc::clone(&seen);
                let repo = repo.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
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
                    let stream_body = match serde_json::from_slice::<Value>(&body) {
                        Ok(request) => {
                            let events = responses_events(&request, &repo);
                            seen.lock().unwrap().push(request);
                            events
                                .iter()
                                .map(|e| {
                                    format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())
                                })
                                .collect::<String>()
                        }
                        Err(_) => String::new(),
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream_body}",
                        stream_body.len()
                    );
                });
            }
        });
        Self { url, requests }
    }
}

fn codex_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CODEX_BIN") {
        return Some(PathBuf::from(path));
    }
    let on_path = Command::new("codex")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    on_path.then(|| PathBuf::from("codex"))
}

fn toml_string(value: &str) -> String {
    Value::String(value.to_string()).to_string()
}

fn delegate_through_codex(task_delay: Duration, tool_timeout_sec: u64) -> (String, bool) {
    let codex = codex_binary().expect("codex not found: set CODEX_BIN or put codex on PATH");
    let ollama = FakeOllama::start(task_delay);
    let bench = Workbench::new();
    let responses = FakeResponses::start(bench.repo());
    let home = bench.path("codex-home");
    let codex_home = home.join(".codex");
    std::fs::create_dir_all(&codex_home).unwrap();
    let env: String = bench
        .env(&ollama.url)
        .into_iter()
        .map(|(key, value)| format!("{key} = {}\n", toml_string(&value)))
        .collect();
    std::fs::write(
        codex_home.join("config.toml"),
        format!(
            "model = \"fake\"\nmodel_provider = \"fake\"\n\
             [model_providers.fake]\nname = \"fake\"\nbase_url = {}\nwire_api = \"responses\"\nrequires_openai_auth = false\n\
             [mcp_servers.nanna]\ncommand = {}\nargs = [\"mcp-serve\", \"--model\", \"gemma4:e4b\"]\n\
             tool_timeout_sec = {tool_timeout_sec}\n[mcp_servers.nanna.env]\n{env}",
            toml_string(&responses.url),
            toml_string(env!("CARGO_BIN_EXE_nanna")),
        ),
    )
    .unwrap();

    let out = Command::new(codex)
        .args([
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--dangerously-bypass-approvals-and-sandbox",
            "delegate the change to nanna",
        ])
        .env("HOME", &home)
        .env("CODEX_HOME", &codex_home)
        .env_remove("OPENAI_API_KEY")
        .current_dir(bench.repo())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{out:?}");
    assert!(!ollama.requests.lock().unwrap().is_empty());
    let call_succeeded = stdout.lines().any(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|event| {
            event["type"] == "item.completed"
                && event["item"]["type"] == "mcp_tool_call"
                && event["item"]["status"] == "completed"
                && event["item"]["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("+pub fn sub() {}"))
        })
    });
    assert_eq!(responses.requests.lock().unwrap().len(), 2);
    (stdout, call_succeeded)
}

#[test]
#[ignore = "drives the installed Codex against a fake model server; needs `codex` on PATH or CODEX_BIN"]
fn a_real_codex_session_delegates_a_change() {
    let (stdout, succeeded) = delegate_through_codex(Duration::ZERO, 60);
    assert!(succeeded, "{stdout}");
}

#[test]
#[ignore = "drives the installed Codex for a minute; needs `codex` on PATH or CODEX_BIN"]
fn a_real_codex_session_waits_out_a_task_longer_than_the_default_timeout() {
    let (stdout, succeeded) = delegate_through_codex(Duration::from_secs(75), 600);
    assert!(succeeded, "{stdout}");
}

#[test]
#[ignore = "drives the installed Codex for a minute; needs `codex` on PATH or CODEX_BIN"]
fn a_real_codex_session_gives_up_on_a_task_longer_than_the_default_timeout() {
    let (stdout, succeeded) = delegate_through_codex(Duration::from_secs(75), 60);
    assert!(!succeeded, "{stdout}");
    assert!(
        stdout.contains("timed out awaiting tools/call after 60s"),
        "{stdout}"
    );
}
