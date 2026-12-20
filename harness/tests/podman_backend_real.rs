use model::types::{ChatMessage, ChatRequest};
use model::{ModelProvider, OllamaConfig, OllamaProvider};
use nanna::model_gate::ModelBackend;
use nanna::podman_backend::{container_name, HttpProbe, PodmanOllama};
use nanna::sidecar::SystemRunner;
use std::process::Command;
use std::sync::Arc;

#[tokio::test]
async fn a_real_container_serves_a_model_and_is_removed() {
    let (Ok(image), Ok(volume), Ok(model)) = (
        std::env::var("NANNA_REAL_OLLAMA_IMAGE"),
        std::env::var("NANNA_REAL_OLLAMA_VOLUME"),
        std::env::var("NANNA_REAL_OLLAMA_MODEL"),
    ) else {
        return;
    };
    let backend = PodmanOllama {
        runner: Arc::new(SystemRunner),
        probe: Arc::new(HttpProbe::default()),
        image,
        volume,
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
