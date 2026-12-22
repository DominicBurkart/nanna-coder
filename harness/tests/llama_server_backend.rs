use async_trait::async_trait;
use nanna::llama_server_backend::{PodmanLlamaServer, ReadyProbe, Routed, Settings};
use nanna::model_gate::ModelBackend;
use nanna::sidecar::{CommandRunner, RunOutput};
use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Runner {
    calls: Mutex<Vec<Vec<String>>>,
    fail: Option<&'static str>,
    port: &'static str,
}

impl CommandRunner for Runner {
    fn run(&self, _program: &str, args: &[String]) -> std::io::Result<RunOutput> {
        self.calls.lock().unwrap().push(args.to_vec());
        let failed = self.fail.is_some_and(|verb| args[0] == verb);
        Ok(RunOutput {
            success: !failed,
            stdout: if args[0] == "port" {
                self.port.to_string()
            } else {
                String::new()
            },
            stderr: if failed { "boom".into() } else { String::new() },
        })
    }
}

struct Probe {
    ready_after: usize,
    asked: AtomicUsize,
    urls: Mutex<Vec<String>>,
}

#[async_trait]
impl ReadyProbe for Probe {
    async fn ready(&self, base_url: &str) -> bool {
        self.urls.lock().unwrap().push(base_url.to_string());
        self.asked.fetch_add(1, Ordering::SeqCst) >= self.ready_after
    }
}

fn settings(vars: &[(&str, &str)]) -> Result<Option<Settings>, String> {
    let vars: HashMap<String, OsString> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), OsString::from(v)))
        .collect();
    Settings::from_lookup(&|name| vars.get(name).cloned())
}

fn backend(
    fail: Option<&'static str>,
    port: &'static str,
    ready_after: usize,
) -> (Arc<Runner>, Arc<Probe>, PodmanLlamaServer) {
    let runner = Arc::new(Runner {
        fail,
        port,
        ..Runner::default()
    });
    let probe = Arc::new(Probe {
        ready_after,
        asked: AtomicUsize::new(0),
        urls: Mutex::default(),
    });
    let settings = settings(&[("NANNA_LLAMA_SERVER_MODEL", "nano:iq2=nano.gguf")])
        .unwrap()
        .unwrap();
    let backend = PodmanLlamaServer::new(runner.clone(), probe.clone(), settings);
    (runner, probe, backend)
}

fn verbs(runner: &Runner) -> Vec<String> {
    runner
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c[0].clone())
        .collect()
}

#[test]
fn nothing_is_configured_without_a_model() {
    assert_eq!(settings(&[]).unwrap(), None);
    assert_eq!(
        settings(&[("NANNA_LLAMA_SERVER_CONTEXT", "9")]).unwrap(),
        None
    );
}

#[test]
fn settings_have_pinned_defaults_and_can_be_overridden() {
    let defaults = settings(&[("NANNA_LLAMA_SERVER_MODEL", "nano=a.gguf")])
        .unwrap()
        .unwrap();
    assert_eq!(defaults.model, "nano");
    assert_eq!(defaults.file, "a.gguf");
    assert!(defaults.image.contains("@sha256:"));
    assert_eq!(defaults.volume, "nanna-models");
    assert_eq!(defaults.device, "/dev/dri/renderD128");
    assert_eq!(defaults.context, 262_144);
    let custom = settings(&[
        ("NANNA_LLAMA_SERVER_MODEL", "nano=a.gguf"),
        ("NANNA_LLAMA_SERVER_IMAGE", "img"),
        ("NANNA_LLAMA_SERVER_VOLUME", "vol"),
        ("NANNA_LLAMA_SERVER_DEVICE", "/dev/dri/renderD129"),
        ("NANNA_LLAMA_SERVER_CONTEXT", "4096"),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(
        (custom.image.as_str(), custom.volume.as_str()),
        ("img", "vol")
    );
    assert_eq!(
        (custom.device.as_str(), custom.context),
        ("/dev/dri/renderD129", 4096)
    );
}

#[test]
fn bad_settings_are_refused() {
    for model in [
        "nano",
        "=a.gguf",
        "nano=",
        "nano=../a.gguf",
        "nano=/a.gguf",
        "nano=-x",
    ] {
        assert!(
            settings(&[("NANNA_LLAMA_SERVER_MODEL", model)]).is_err(),
            "{model}"
        );
    }
    for context in ["0", "lots"] {
        assert!(settings(&[
            ("NANNA_LLAMA_SERVER_MODEL", "nano=a.gguf"),
            ("NANNA_LLAMA_SERVER_CONTEXT", context),
        ])
        .is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn start_runs_the_server_on_the_gpu_and_waits_until_ready() {
    let (runner, probe, backend) = backend(None, "127.0.0.1:40123\n", 2);
    let url = backend.start("nano:iq2").await.unwrap();
    assert_eq!(url, "http://127.0.0.1:40123/v1");
    assert_eq!(probe.urls.lock().unwrap().len(), 3);
    assert_eq!(probe.urls.lock().unwrap()[0], "http://127.0.0.1:40123");
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls[0], ["rm", "-f", "--ignore", "nanna-model-nano-iq2"]);
    let run = calls.iter().find(|c| c[0] == "run").unwrap().join(" ");
    for part in [
        "--pull=never",
        "--name nanna-model-nano-iq2",
        "-p 127.0.0.1::8080",
        "-v nanna-models:/models:ro",
        "--device /dev/dri/renderD128",
        "--group-add keep-groups",
        "--security-opt no-new-privileges",
        "-m /models/nano.gguf",
        "-c 262144",
        "-np 1",
        "--jinja",
    ] {
        assert!(run.contains(part), "{part} missing from {run}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_that_exits_before_ready_is_removed() {
    let (runner, _, backend) = backend(Some("container"), "127.0.0.1:1\n", 99);
    let error = backend.start("nano:iq2").await.unwrap_err();
    assert!(error.contains("exited before it was ready"), "{error}");
    assert_eq!(verbs(&runner).last().unwrap(), "rm");
}

#[tokio::test]
async fn failures_from_podman_are_reported() {
    let (runner, _, backend_without_run) = backend(Some("run"), "", 0);
    assert!(backend_without_run
        .start("nano:iq2")
        .await
        .unwrap_err()
        .contains("boom"));
    assert_eq!(verbs(&runner), ["rm", "run", "rm"]);
    let (_, _, no_port) = backend(None, "", 0);
    assert!(no_port
        .start("nano:iq2")
        .await
        .unwrap_err()
        .contains("published no port"));
    let (_, _, no_rm) = backend(Some("rm"), "", 0);
    assert!(no_rm.start("nano:iq2").await.is_err());
    assert!(no_rm.stop("nano:iq2").await.is_err());
}

#[tokio::test]
async fn another_model_name_is_refused() {
    let (runner, _, backend) = backend(None, "", 0);
    assert!(backend.start("other").await.is_err());
    assert!(runner.calls.lock().unwrap().is_empty());
}

struct Named(&'static str, Mutex<Vec<String>>);

#[async_trait]
impl ModelBackend for Named {
    async fn start(&self, model: &str) -> Result<String, String> {
        self.1.lock().unwrap().push(format!("start {model}"));
        Ok(self.0.to_string())
    }
    async fn stop(&self, model: &str) -> Result<(), String> {
        self.1.lock().unwrap().push(format!("stop {model}"));
        Ok(())
    }
}

#[tokio::test]
async fn routing_is_by_model_name() {
    let nano = Arc::new(Named("llama", Mutex::default()));
    let rest = Arc::new(Named("ollama", Mutex::default()));
    let routed = Routed::new("nano", nano.clone(), rest.clone());
    assert_eq!(routed.start("nano").await.unwrap(), "llama");
    assert_eq!(routed.start("gemma4:e4b").await.unwrap(), "ollama");
    routed.stop("nano").await.unwrap();
    routed.stop("gemma4:e4b").await.unwrap();
    assert_eq!(*nano.1.lock().unwrap(), ["start nano", "stop nano"]);
    assert_eq!(
        *rest.1.lock().unwrap(),
        ["start gemma4:e4b", "stop gemma4:e4b"]
    );
}

#[tokio::test]
#[ignore = "needs podman, a GPU and a GGUF: set NANNA_LLAMA_SERVER_MODEL"]
async fn serves_a_real_model_in_a_container() {
    use model::ModelProvider;

    let Some(settings) = Settings::from_lookup(&|n| std::env::var_os(n)).unwrap() else {
        eprintln!("skipped: NANNA_LLAMA_SERVER_MODEL is not set");
        return;
    };
    let name = settings.model.clone();
    let backend = PodmanLlamaServer::new(
        Arc::new(nanna::sidecar::SystemRunner),
        Arc::new(nanna::llama_server_backend::HealthProbe::default()),
        settings,
    );
    let url = backend.start(&name).await.unwrap();
    let provider = model::OpenAiCompatProvider::new(model::OpenAiCompatConfig::new(url)).unwrap();
    let request = model::types::ChatRequest::new(
        &name,
        vec![model::types::ChatMessage::user(
            "Reply with the word ready.",
        )],
    );
    let reply = provider.chat(request).await;
    backend.stop(&name).await.unwrap();
    assert!(reply.unwrap().choices[0].message.content.is_some());
}

struct Crashed(Mutex<Vec<String>>);

impl CommandRunner for Crashed {
    fn run(&self, _program: &str, args: &[String]) -> std::io::Result<RunOutput> {
        self.0.lock().unwrap().push(args[0].clone());
        let (stdout, stderr) = match args[0].as_str() {
            "port" => ("127.0.0.1:1\n", ""),
            "container" => ("false\n", ""),
            "logs" => ("from stdout\n", "E failed to open the GGUF\n"),
            _ => ("", ""),
        };
        Ok(RunOutput {
            success: true,
            stdout: stdout.into(),
            stderr: stderr.into(),
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_crash_report_carries_both_log_streams() {
    let runner = Arc::new(Crashed(Mutex::default()));
    let probe = Arc::new(Probe {
        ready_after: 99,
        asked: AtomicUsize::new(0),
        urls: Mutex::default(),
    });
    let settings = settings(&[("NANNA_LLAMA_SERVER_MODEL", "nano=a.gguf")])
        .unwrap()
        .unwrap();
    let backend = PodmanLlamaServer::new(runner.clone(), probe, settings);
    let error = backend.start("nano").await.unwrap_err();
    assert!(error.contains("E failed to open the GGUF"), "{error}");
    assert!(error.contains("from stdout"), "{error}");
    assert_eq!(runner.0.lock().unwrap().last().unwrap(), "rm");
}
