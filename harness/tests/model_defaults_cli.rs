#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

fn fake_ollama() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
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
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let model = request["model"].as_str().unwrap_or_default();
                seen.lock().unwrap().push(request.clone());
                let reply = serde_json::json!({
                    "model": model,
                    "message": { "role": "assistant", "content": "done" },
                    "done": true
                });
                let answer = reply.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            });
        }
    });
    (url, requests)
}

fn requests_sent(
    args: &[&str],
    nanna_model: &str,
    envs: &[(&str, &str)],
) -> Vec<serde_json::Value> {
    let (url, requests) = fake_ollama();
    let work = tempfile::tempdir().unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(work.path())
        .status()
        .unwrap();
    assert!(init.success());
    let out = Command::new(env!("CARGO_BIN_EXE_nanna"))
        .args(args)
        .current_dir(work.path())
        .env("NANNA_OLLAMA_URL", url)
        .env("NANNA_MODEL", nanna_model)
        .env("NANNA_CONFIG_DIR", work.path().join("config"))
        .env_remove("NANNA_NUM_CTX")
        .env_remove("NANNA_MODEL_TIMEOUT_SECS")
        .env_remove("NANNA_AUDIT_TIMEOUT_SECS")
        .envs(envs.iter().copied())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sent = requests.lock().unwrap().clone();
    assert!(!sent.is_empty(), "no chat request reached the model");
    sent
}

fn models_requested(args: &[&str], nanna_model: &str) -> Vec<String> {
    requests_sent(args, nanna_model, &[])
        .iter()
        .map(|request| request["model"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn chat_and_agent_take_the_flag_then_nanna_model() {
    for command in ["chat", "agent"] {
        let base = [command, "--no-ensure-pod", "--prompt", "hello"];
        let from_env = models_requested(&base, "from-env:1b");
        assert!(from_env.iter().all(|m| m == "from-env:1b"), "{from_env:?}");

        let flagged = [&base[..], &["--model", "from-flag:1b"]].concat();
        let from_flag = models_requested(&flagged, "from-env:1b");
        assert!(
            from_flag.iter().all(|m| m == "from-flag:1b"),
            "{from_flag:?}"
        );
    }
}

#[test]
fn nanna_num_ctx_reaches_every_model_request() {
    for command in ["chat", "agent"] {
        let args = [command, "--no-ensure-pod", "--prompt", "hello"];
        let sent = requests_sent(&args, "from-env:1b", &[("NANNA_NUM_CTX", "8192")]);
        assert!(
            sent.iter().all(|r| r["options"]["num_ctx"] == 8192),
            "{sent:?}"
        );
    }
}

#[test]
fn an_unusable_num_ctx_stops_the_command_and_names_the_variable() {
    let out = Command::new(env!("CARGO_BIN_EXE_nanna"))
        .args(["chat", "--no-ensure-pod", "--prompt", "hello"])
        .env("NANNA_NUM_CTX", "lots")
        .env_remove("NANNA_MODEL_TIMEOUT_SECS")
        .env_remove("NANNA_AUDIT_TIMEOUT_SECS")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("NANNA_NUM_CTX"));
}
