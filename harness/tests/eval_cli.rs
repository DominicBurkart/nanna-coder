#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const PODMAN: &str = r#"#!/bin/sh
echo "$@" >> "$FAKE_PODMAN/calls"
case "$1" in
run)
  for arg in "$@"; do
    case "$arg" in
      -v=*:/work:Z) arg=${arg#-v=}; echo "${arg%:/work:Z}" > "$FAKE_PODMAN/tree" ;;
      -v=*:/nanna-check:ro,Z) arg=${arg#-v=}; echo "${arg%:/nanna-check:ro,Z}" > "$FAKE_PODMAN/check" ;;
    esac
  done
  ;;
exec)
  cd "$(cat "$FAKE_PODMAN/tree")" && exec sh "$(cat "$FAKE_PODMAN/check")/check"
  ;;
esac
"#;

fn reply(request: &Value) -> Value {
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
    json!({ "model": request["model"], "message": message, "done": true,
            "prompt_eval_count": 10, "eval_count": 5 })
}

fn fake_ollama(chats: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let chats = Arc::clone(&chats);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    line.clear();
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                chats.fetch_add(1, Ordering::SeqCst);
                let answer = reply(&request).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            });
        }
    });
    url
}

struct Bench {
    root: tempfile::TempDir,
    ollama: String,
    chats: Arc<AtomicUsize>,
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

impl Bench {
    fn new() -> Self {
        let chats = Arc::new(AtomicUsize::new(0));
        let bench = Self {
            root: tempfile::tempdir().unwrap(),
            ollama: fake_ollama(Arc::clone(&chats)),
            chats,
        };
        std::fs::create_dir_all(bench.path("repo/src")).unwrap();
        std::fs::write(bench.path("repo/src/lib.rs"), "pub fn add() {}\n").unwrap();
        let repo = bench.path("repo");
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &["remote", "add", "origin", "git@github.com:you/demo.git"],
        );
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        std::fs::create_dir_all(bench.path("bin")).unwrap();
        std::fs::create_dir_all(bench.path("podman")).unwrap();
        std::fs::write(bench.path("bin/podman"), PODMAN).unwrap();
        std::fs::set_permissions(
            bench.path("bin/podman"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(bench.nanna(&["init"]).status.success());
        bench
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(rel)
    }

    fn case(&self, name: &str, check: &str) {
        let dir = self.path("cases").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base"), "HEAD\n").unwrap();
        std::fs::write(dir.join("task"), "add a sub function to src/lib.rs\n").unwrap();
        std::fs::write(dir.join("check"), check).unwrap();
    }

    fn nanna(&self, args: &[&str]) -> Output {
        let path = std::env::join_paths(
            std::iter::once(self.path("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_nanna"))
            .args(args)
            .current_dir(self.path("repo"))
            .env("PATH", path)
            .env("FAKE_PODMAN", self.path("podman"))
            .env("NANNA_CONFIG_DIR", self.path("config"))
            .env("NANNA_QUEUE_PATH", self.path("state/queue.jsonl"))
            .env(
                "NANNA_DELEGATIONS_PATH",
                self.path("state/delegations.jsonl"),
            )
            .env("NANNA_OLLAMA_URL", &self.ollama)
            .env_remove("RUST_LOG")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap()
    }

    fn records(&self, out: &str) -> Vec<Value> {
        std::fs::read_to_string(self.path(out).join("results.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn eval(&self, out: &str) -> Output {
        self.eval_with(out, &[])
    }

    fn eval_with(&self, out: &str, extra: &[&str]) -> Output {
        let cases = self.path("cases").display().to_string();
        let repo = self.path("repo").display().to_string();
        let out = self.path(out).display().to_string();
        let mut args = vec![
            "eval",
            "run",
            "--cases",
            &cases,
            "--repo-path",
            &repo,
            "--identity",
            "implementer",
            "--audit-model",
            "gemma4:e4b",
            "--image",
            "fixture:latest",
            "--repeat",
            "2",
            "--out",
            &out,
        ];
        args.extend(extra);
        self.nanna(&args)
    }
}

#[test]
fn run_scores_every_case_in_a_networkless_container_and_compare_reads_it_back() {
    let bench = Bench::new();
    bench.case("has-sub", "grep -q 'pub fn sub' src/lib.rs\n");
    bench.case("has-mul", "grep -q 'pub fn mul' src/lib.rs\n");

    let out = bench.eval("first");
    assert!(out.status.success(), "{out:?}");
    let records = bench.records("first");
    assert_eq!(records.len(), 4);
    for record in &records {
        let expected = if record["case"] == "has-sub" {
            "pass"
        } else {
            "fail"
        };
        assert_eq!(record["verdict"], expected, "{record}");
        assert!(record["iterations"].as_u64().unwrap() > 0, "{record}");
        assert!(record["tokens"].as_u64().unwrap() > 0, "{record}");
        assert!(record["seconds"].as_f64().unwrap() >= 0.0, "{record}");
    }
    let calls = std::fs::read_to_string(bench.path("podman/calls")).unwrap();
    let runs: Vec<&str> = calls
        .lines()
        .filter(|line| line.starts_with("run "))
        .collect();
    assert_eq!(runs.len(), 4, "{calls}");
    assert!(
        runs.iter().all(|line| line.contains("--network=none")),
        "{calls}"
    );
    for run in &runs {
        let name = run.split(' ').find(|word| word.starts_with("nanna-eval-"));
        let name = name.unwrap();
        let checked = calls.lines().any(|line| {
            let words: Vec<&str> = line.split(' ').collect();
            words[0] == "exec" && words.contains(&name) && line.contains("-w /work ")
        });
        assert!(checked, "no exec in /work of {name}: {calls}");
    }
    assert_eq!(
        std::fs::read_to_string(bench.path("repo/src/lib.rs")).unwrap(),
        "pub fn add() {}\n"
    );

    assert!(bench.eval("second").status.success());
    let first = bench.path("first").display().to_string();
    let second = bench.path("second").display().to_string();
    let compared = bench.nanna(&["eval", "compare", &first, &second]);
    assert!(compared.status.success(), "{compared:?}");
    let text = String::from_utf8(compared.stdout).unwrap();
    assert!(text.contains("has-sub"), "{text}");
    assert!(text.contains("2/4"), "{text}");
}

#[test]
fn a_bad_case_stops_the_run_before_any_model_call() {
    let bench = Bench::new();
    bench.case("broken", "true\n");
    std::fs::write(bench.path("cases/broken/base"), "no-such-commit\n").unwrap();
    let out = bench.eval("out");
    assert!(!out.status.success(), "{out:?}");
    assert!(!bench.path("out/results.jsonl").exists());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("no-such-commit"), "{error}");
    assert_eq!(bench.chats.load(Ordering::SeqCst), 0);
}

#[test]
fn a_repository_card_names_the_model_of_completed_and_failed_runs() {
    let bench = Bench::new();
    bench.case("has-sub", "grep -q 'pub fn sub' src/lib.rs\n");
    let card = std::fs::read_to_string(bench.path("config/agents/implementer.toml")).unwrap();
    assert!(card.contains("gemma4:e4b"), "{card}");
    std::fs::create_dir_all(bench.path("repo/.nanna/agents")).unwrap();
    std::fs::write(
        bench.path("repo/.nanna/agents/implementer.toml"),
        card.replace("gemma4:e4b", "repo-model:1"),
    )
    .unwrap();

    for (out, extra, verdict) in [
        ("done", &[][..], "pass"),
        ("cut-off", &["--max-iterations", "1"][..], "error"),
    ] {
        let run = bench.eval_with(out, extra);
        assert!(run.status.success(), "{run:?}");
        for record in bench.records(out) {
            assert_eq!(record["verdict"], verdict, "{record}");
            assert_eq!(record["model"], "repo-model:1", "{record}");
        }
    }
}
