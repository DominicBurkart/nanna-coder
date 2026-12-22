#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct Reaper(Child);

impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_exit(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline && child.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(50));
    }
    child.try_wait().unwrap()
}

fn serve_then_signal(signal: i32) {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/identities/global");
    copy_dir(&fixtures, &dir.path().join("config/agents"));
    let mut child = Reaper(
        Command::new(env!("CARGO_BIN_EXE_nanna"))
            .arg("mcp-serve")
            .env("NANNA_QUEUE_PATH", dir.path().join("queue.jsonl"))
            .env("NANNA_MODEL", "qwen3:0.6b")
            .env("NANNA_CONFIG_DIR", dir.path().join("config"))
            .env("HOME", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    let mut replies = BufReader::new(child.0.stdout.take().unwrap());
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"ping"}}"#).unwrap();
    stdin.flush().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = replies.read_line(&mut line).unwrap_or(0);
        let _ = sender.send(read);
    });
    let bytes = receiver.recv_timeout(Duration::from_secs(30)).unwrap_or(0);
    assert!(bytes > 0, "mcp-serve never answered on stdout");
    assert_eq!(unsafe { libc::kill(child.0.id() as i32, signal) }, 0);
    let status = wait_for_exit(&mut child.0, Duration::from_secs(10));
    let status = status.expect("mcp-serve is still running with stdin open after the signal");
    assert!(status.success(), "{status:?}");
    drop(stdin);
}

#[test]
fn mcp_serve_exits_on_sigterm_while_stdin_stays_open() {
    serve_then_signal(libc::SIGTERM);
}

#[test]
fn mcp_serve_exits_on_sigint_while_stdin_stays_open() {
    serve_then_signal(libc::SIGINT);
}

fn stub_ollama(generated: std::sync::Arc<std::sync::atomic::AtomicBool>) -> std::net::SocketAddr {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let length = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap_or(0))
                })
                .unwrap_or(0usize);
            let mut body = vec![0u8; length];
            let _ = stream.read_exact(&mut body);
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let reply = match path.as_str() {
                "/api/tags" => r#"{"models":[{"name":"qwen3:0.6b"}]}"#,
                "/api/generate" => {
                    generated.store(true, std::sync::atomic::Ordering::SeqCst);
                    "{}"
                }
                _ => {
                    held.push(stream);
                    continue;
                }
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    address
}

fn fake_podman(dir: &Path, port: u16) -> std::path::PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> {log}\ncase \"$1\" in\n  port) echo 127.0.0.1:{port} ;;\nesac\nexit 0\n",
        log = dir.join("podman.log").display()
    );
    let path = bin.join("podman");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    bin
}

fn managed_command(dir: &Path, bin: &Path) -> Command {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/identities/global");
    copy_dir(&fixtures, &dir.join("config/agents"));
    std::fs::create_dir_all(dir.join("run")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nanna"));
    command
        .arg("mcp-serve")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("NANNA_MANAGED_MODELS", "1")
        .env("NANNA_MODEL", "qwen3:0.6b")
        .env("NANNA_QUEUE_PATH", dir.join("queue.jsonl"))
        .env("NANNA_CONFIG_DIR", dir.join("config"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("HOME", dir)
        .env("RUST_LOG", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn podman_log(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("podman.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn managed_mcp_serve_removes_its_model_container_on_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let generated = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let address = stub_ollama(generated.clone());
    let bin = fake_podman(dir.path(), address.port());
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", "git@github.com:example/repo.git"],
    ] {
        assert!(Command::new("git")
            .args(&args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    let mut child = Reaper(managed_command(dir.path(), &bin).spawn().unwrap());
    let mut stdin = child.0.stdin.take().unwrap();
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "assign_task",
            "arguments": {
                "description": "Say hello.",
                "repo_path": repo,
                "identity": "rust-implementer",
                "max_iterations": 1
            },
            "task": { "ttl": 600000 }
        }
    });
    writeln!(stdin, "{request}").unwrap();
    stdin.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !generated.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "the model container never came up: {:?}",
            podman_log(dir.path())
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(unsafe { libc::kill(child.0.id() as i32, libc::SIGTERM) }, 0);
    let status = wait_for_exit(&mut child.0, Duration::from_secs(30))
        .expect("mcp-serve is still running after SIGTERM");
    assert!(status.success(), "{status:?}");
    let log = podman_log(dir.path());
    assert!(log.iter().any(|l| l.starts_with("run ")), "{log:?}");
    assert_eq!(
        log.last().map(String::as_str),
        Some("rm -f --ignore nanna-model-qwen3-0-6b"),
        "{log:?}"
    );
}

#[test]
fn managed_mcp_serve_refuses_the_pi_route_before_touching_podman() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_podman(dir.path(), 1);
    let mut child = Reaper(
        managed_command(dir.path(), &bin)
            .arg("--pi-route")
            .spawn()
            .unwrap(),
    );
    let status = wait_for_exit(&mut child.0, Duration::from_secs(30)).expect("it should refuse");
    assert!(!status.success());
    assert!(podman_log(dir.path()).is_empty());
}
