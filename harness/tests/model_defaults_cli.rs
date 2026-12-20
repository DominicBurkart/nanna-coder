#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

fn fake_ollama() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let models = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&models);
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
                let answer = match serde_json::from_slice::<serde_json::Value>(&body) {
                    Ok(request) => {
                        let model = request["model"].as_str().unwrap_or_default();
                        seen.lock().unwrap().push(model.to_string());
                        serde_json::json!({
                            "model": model,
                            "message": { "role": "assistant", "content": "done" },
                            "done": true
                        })
                    }
                    Err(_) => serde_json::json!({ "models": [] }),
                }
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            });
        }
    });
    (url, models)
}

fn models_requested(args: &[&str], nanna_model: &str) -> Vec<String> {
    let (url, models) = fake_ollama();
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
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requested = models.lock().unwrap().clone();
    assert!(!requested.is_empty(), "no chat request reached the model");
    requested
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
