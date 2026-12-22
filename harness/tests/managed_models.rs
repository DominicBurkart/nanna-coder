use async_trait::async_trait;
use model::provider::ModelResult;
use model::types::{ChatMessage, ChatRequest, ChatResponse, Choice, FinishReason, ModelInfo};
use model::ModelProvider;
use nanna::managed_models::{GatedProvider, ManagedModels};
use nanna::model_gate::{ModelBackend, ModelGate, RequestKey};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn push(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }
    fn take(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

struct Backend(Arc<Log>);

#[async_trait]
impl ModelBackend for Backend {
    async fn start(&self, model: &str) -> Result<String, String> {
        tokio::time::sleep(Duration::from_secs(120)).await;
        self.0.push(format!("start {model}"));
        Ok(format!("http://{model}"))
    }
    async fn stop(&self, model: &str) -> Result<(), String> {
        self.0.push(format!("stop {model}"));
        Ok(())
    }
}

struct Endpoint(Arc<Log>, String);

#[async_trait]
impl ModelProvider for Endpoint {
    async fn chat(&self, request: ChatRequest) -> ModelResult<ChatResponse> {
        self.0.push(format!("chat {} on {}", request.model, self.1));
        Ok(ChatResponse {
            choices: vec![Choice {
                message: ChatMessage::assistant("ok"),
                finish_reason: Some(FinishReason::Stop),
            }],
            usage: None,
        })
    }
    async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
        Ok(Vec::new())
    }
    async fn health_check(&self) -> ModelResult<()> {
        Ok(())
    }
    fn provider_name(&self) -> &'static str {
        "test"
    }
}

fn models() -> (Arc<Log>, Arc<ManagedModels>, GatedProvider) {
    let log = Arc::new(Log::default());
    let gate = ModelGate::new(Arc::new(Backend(log.clone())), NonZeroUsize::MIN);
    let endpoints = log.clone();
    let models = ManagedModels::new(
        gate,
        Box::new(move |url| {
            Ok(Arc::new(Endpoint(endpoints.clone(), url.to_string())) as Arc<dyn ModelProvider>)
        }),
    );
    let provider = GatedProvider::new(models.clone());
    (log, models, provider)
}

fn key(n: u64) -> RequestKey {
    RequestKey {
        at: jiff::Timestamp::from_second(n as i64).unwrap(),
        seq: n,
    }
}

fn ask(model: &str) -> ChatRequest {
    ChatRequest::new(model, vec![ChatMessage::user("hi")])
}

#[tokio::test(start_paused = true)]
async fn a_chat_outside_any_task_starts_and_stops_its_model() {
    let (log, _models, provider) = models();
    provider.chat(ask("a")).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(log.take(), ["start a", "chat a on http://a", "stop a"]);
}

#[tokio::test(start_paused = true)]
async fn an_audit_prepared_before_its_timeout_survives_a_slow_model_swap() {
    let (log, models, provider) = models();
    let provider = Arc::new(provider);
    let permit = models.reserve("lean", key(1)).admit().await.unwrap();
    let older = models.reserve("third", key(2));
    let older = tokio::spawn(older.admit());
    let task = async {
        provider.chat(ask("lean")).await.unwrap();
        models.prepare("auditor").await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), provider.chat(ask("auditor")))
            .await
            .expect("the swap counted against the audit timeout")
            .unwrap();
        provider.chat(ask("lean")).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(3600), models.hold(permit, key(1), task))
        .await
        .expect("deadlock");
    drop(older.await.unwrap().unwrap());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        log.take(),
        [
            "start lean",
            "chat lean on http://lean",
            "stop lean",
            "start auditor",
            "chat auditor on http://auditor",
            "stop auditor",
            "start lean",
            "chat lean on http://lean",
            "stop lean",
            "start third",
            "stop third",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn an_audit_on_the_tasks_own_model_keeps_it_running() {
    let (log, models, provider) = models();
    let permit = models.reserve("a", key(1)).admit().await.unwrap();
    let task = async {
        models.prepare("a").await.unwrap();
        provider.chat(ask("a")).await.unwrap();
    };
    models.hold(permit, key(1), task).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(log.take(), ["start a", "chat a on http://a", "stop a"]);
}

#[test]
fn only_one_process_may_manage_model_containers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let held = nanna::managed_models::lock_host(&path).unwrap();
    let refused = nanna::managed_models::lock_host(&path).unwrap_err();
    assert!(refused.to_string().contains("already manages"), "{refused}");
    drop(held);
    nanna::managed_models::lock_host(&path).unwrap();
}
