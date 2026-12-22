use async_trait::async_trait;
use nanna::model_gate::ModelBackend;
use nanna::podman_backend::{container_name, ModelProbe, PodmanOllama};
use nanna::sidecar::{CommandRunner, RunOutput};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Runner {
    calls: Mutex<Vec<String>>,
    fail: Option<&'static str>,
    leftovers: Mutex<String>,
}

impl CommandRunner for Runner {
    fn run(&self, program: &str, args: &[String]) -> std::io::Result<RunOutput> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{program} {}", args.join(" ")));
        let failed = self.fail.is_some_and(|verb| args[0] == verb);
        Ok(RunOutput {
            success: !failed,
            stdout: match args[0].as_str() {
                "port" => "127.0.0.1:40123\n".to_string(),
                "ps" => self.leftovers.lock().unwrap().clone(),
                _ => String::new(),
            },
            stderr: if failed { "boom".into() } else { String::new() },
        })
    }
}

struct Probe {
    present: bool,
    loaded: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelProbe for Probe {
    async fn reachable(&self, _base_url: &str) -> bool {
        true
    }
    async fn has_model(&self, _base_url: &str, _model: &str) -> Result<bool, String> {
        Ok(self.present)
    }
    async fn load(&self, base_url: &str, model: &str) -> Result<(), String> {
        self.loaded
            .lock()
            .unwrap()
            .push(format!("{model}@{base_url}"));
        Ok(())
    }
}

fn backend(fail: Option<&'static str>, present: bool) -> (Arc<Runner>, Arc<Probe>, PodmanOllama) {
    let runner = Arc::new(Runner {
        fail,
        ..Runner::default()
    });
    let probe = Arc::new(Probe {
        present,
        loaded: Mutex::new(Vec::new()),
    });
    let backend = PodmanOllama {
        runner: runner.clone(),
        probe: probe.clone(),
        image: "img".into(),
        volume: "vol".into(),
        in_flight: Arc::default(),
    };
    (runner, probe, backend)
}

fn verbs(runner: &Runner) -> Vec<String> {
    runner
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.split(' ').nth(1).unwrap().to_string())
        .collect()
}

#[test]
fn container_names_are_safe_for_podman() {
    assert_eq!(container_name("gemma4:e4b"), "nanna-model-gemma4-e4b");
    assert_eq!(container_name("hf.co/a/b"), "nanna-model-hf-co-a-b");
}

#[tokio::test]
async fn start_publishes_on_loopback_and_loads_the_model_before_returning() {
    let (runner, probe, backend) = backend(None, true);
    let url = backend.start("m:1").await.unwrap();
    assert_eq!(url, "http://127.0.0.1:40123");
    assert_eq!(
        *probe.loaded.lock().unwrap(),
        ["m:1@http://127.0.0.1:40123"]
    );
    let calls = runner.calls.lock().unwrap().clone();
    let run = calls.iter().find(|c| c.starts_with("podman run")).unwrap();
    for part in [
        "--pull=never",
        "-p 127.0.0.1::11434",
        "-v vol:/root/.ollama",
        "OLLAMA_KEEP_ALIVE=-1",
        "--name nanna-model-m-1",
    ] {
        assert!(run.contains(part), "{run} lacks {part}");
    }
}

#[tokio::test]
async fn a_missing_model_fails_fast_and_removes_the_container() {
    let (runner, probe, backend) = backend(None, false);
    let error = backend.start("m:1").await.unwrap_err();
    assert!(error.contains("ollama pull m:1"), "{error}");
    assert!(probe.loaded.lock().unwrap().is_empty());
    assert_eq!(verbs(&runner), ["rm", "run", "port", "rm"]);
}

#[tokio::test]
async fn a_failed_run_is_reported_with_podmans_message() {
    let (_runner, _probe, backend) = backend(Some("run"), true);
    assert_eq!(backend.start("m").await.unwrap_err(), "boom");
}

#[tokio::test]
async fn stop_is_idempotent() {
    let (runner, _probe, backend) = backend(None, true);
    backend.stop("m").await.unwrap();
    assert_eq!(
        *runner.calls.lock().unwrap(),
        ["podman rm -f --ignore nanna-model-m"]
    );
}

#[tokio::test]
async fn leftover_model_containers_are_removed() {
    let (runner, _probe, backend) = backend(None, true);
    backend.sweep().await.unwrap();
    assert_eq!(
        verbs(&runner),
        ["ps"],
        "nothing listed means nothing to remove"
    );
    let listed = Arc::new(Runner::default());
    listed.leftovers.lock().unwrap().push_str("abc\ndef\n");
    let backend = PodmanOllama {
        runner: listed.clone(),
        ..backend
    };
    backend.sweep().await.unwrap();
    assert_eq!(
        listed.calls.lock().unwrap().as_slice(),
        [
            "podman ps -aq --filter name=^nanna-model-",
            "podman rm -f abc def"
        ]
    );
}

struct SlowRun {
    calls: Mutex<Vec<String>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl CommandRunner for SlowRun {
    fn run(&self, _program: &str, args: &[String]) -> std::io::Result<RunOutput> {
        if args[0] == "run" {
            self.release.lock().unwrap().recv().ok();
        }
        self.calls.lock().unwrap().push(args[0].clone());
        Ok(RunOutput {
            success: true,
            stdout: "127.0.0.1:1".into(),
            stderr: String::new(),
        })
    }
}

#[tokio::test]
async fn removing_waits_for_an_abandoned_run_so_no_container_is_orphaned() {
    let (release, receiver) = std::sync::mpsc::channel();
    let runner = Arc::new(SlowRun {
        calls: Mutex::new(Vec::new()),
        release: Mutex::new(receiver),
    });
    let (_unused, _probe, template) = backend(None, true);
    let backend = Arc::new(PodmanOllama {
        runner: runner.clone(),
        ..template
    });
    let starting = tokio::spawn({
        let backend = backend.clone();
        async move { backend.start("m").await }
    });
    while runner.calls.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    starting.abort();
    let stopping = tokio::spawn({
        let backend = backend.clone();
        async move { backend.stop("m").await }
    });
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        *runner.calls.lock().unwrap(),
        ["rm"],
        "removed during the run"
    );
    release.send(()).unwrap();
    stopping.await.unwrap().unwrap();
    assert_eq!(*runner.calls.lock().unwrap(), ["rm", "run", "rm"]);
}
