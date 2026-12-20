use model::types::{ChatMessage, ChatRequest};
use model::{ModelProvider, OllamaConfig, OllamaProvider};
use nanna::model_gate::ModelBackend;
use nanna::podman_backend::{container_name, HttpProbe, PodmanOllama};
use nanna::sidecar::SystemRunner;
use std::process::Command;
use std::sync::Arc;

#[tokio::test]
#[ignore = "needs podman, an Ollama image and a volume holding the model; see TESTING.md"]
async fn a_real_container_serves_a_model_and_is_removed() {
    let setting = |name| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let image = setting("NANNA_REAL_OLLAMA_IMAGE");
    let volume = setting("NANNA_REAL_OLLAMA_VOLUME");
    let model = setting("NANNA_REAL_OLLAMA_MODEL");
    let backend = PodmanOllama {
        runner: Arc::new(SystemRunner),
        probe: Arc::new(HttpProbe::default()),
        image,
        volume,
        in_flight: Arc::default(),
    };
    let base_url = backend.start(&model).await.unwrap();
    let provider =
        OllamaProvider::new(OllamaConfig::default().with_base_url(base_url.as_str())).unwrap();
    let reply = provider
        .chat(ChatRequest::new(
            model.as_str(),
            vec![ChatMessage::user("Say hello.")],
        ))
        .await
        .unwrap();
    assert!(!reply.choices.is_empty());
    backend.stop(&model).await.unwrap();
    let left = Command::new("podman")
        .args(["container", "exists", &container_name(&model)])
        .status()
        .unwrap();
    assert!(!left.success(), "the container survived stop");
}
