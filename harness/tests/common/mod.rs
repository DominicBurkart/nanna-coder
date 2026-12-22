#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct FakeOllama {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Value>>>,
}

pub fn reply(request: &Value) -> Value {
    let tools_offered = request["tools"].as_array().is_some_and(|t| !t.is_empty());
    let tool_answered = request["messages"]
        .as_array()
        .is_some_and(|m| m.iter().any(|m| m["role"] == "tool"));
    let message = if !tools_offered {
        json!({ "role": "assistant", "content": "{\"verdict\":\"allow\"}" })
    } else if tool_answered {
        json!({ "role": "assistant", "content": "done" })
    } else {
        json!({ "role": "assistant", "content": "", "tool_calls": [{ "function": {
            "name": "write_file",
            "arguments": { "path": "src/lib.rs", "content": "pub fn add() {}\npub fn sub() {}\n" }
        }}]})
    };
    json!({ "model": request["model"], "message": message, "done": true })
}

impl FakeOllama {
    pub fn start(task_delay: Duration) -> Self {
        Self::start_slow(task_delay, Duration::ZERO)
    }

    pub fn start_slow(task_delay: Duration, audit_delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let seen = Arc::clone(&seen);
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
                    let answer = match serde_json::from_slice::<Value>(&body) {
                        Ok(request) => {
                            seen.lock().unwrap().push(request.clone());
                            std::thread::sleep(if request["tools"].is_array() {
                                task_delay
                            } else {
                                audit_delay
                            });
                            reply(&request)
                        }
                        Err(_) => json!({ "models": [] }),
                    };
                    let answer = answer.to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                });
            }
        });
        Self { url, requests }
    }
}

pub struct Workbench {
    root: tempfile::TempDir,
}

impl Workbench {
    pub fn new() -> Self {
        let bench = Self {
            root: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(bench.repo().join("src")).unwrap();
        std::fs::write(bench.repo().join("src/lib.rs"), "pub fn add() {}\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "git@github.com:you/demo.git"],
            &["add", "-A"],
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "init",
            ],
        ] {
            let ok = Command::new("git")
                .args(args)
                .current_dir(bench.repo())
                .env_remove("GIT_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_WORK_TREE")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        }
        let ok = bench
            .nanna("http://unused.invalid")
            .arg("init")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        bench
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(rel)
    }

    pub fn repo(&self) -> PathBuf {
        self.path("repo")
    }

    pub fn env(&self, ollama: &str) -> Vec<(&'static str, String)> {
        let path = |rel: &str| self.path(rel).display().to_string();
        vec![
            ("NANNA_CONFIG_DIR", path("config")),
            ("NANNA_QUEUE_PATH", path("state/queue.jsonl")),
            ("NANNA_DELEGATIONS_PATH", path("state/delegations.jsonl")),
            ("NANNA_OLLAMA_URL", ollama.to_string()),
        ]
    }

    pub fn nanna(&self, ollama: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nanna"));
        command
            .current_dir(self.repo())
            .envs(self.env(ollama))
            .env_remove("RUST_LOG")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        command
    }
}
