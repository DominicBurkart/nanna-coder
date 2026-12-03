use async_trait::async_trait;
use harness::auditor::{AuditContext, AuditLog, RuleAuditor, SpawnGate};
use harness::identity::IdentityCatalog;
use harness::mcp::client::NannaMcpClient;
use harness::mcp::NannaMcpServer;
use harness::task::TaskManager;
use model::provider::ModelResult;
use model::types::{
    ChatMessage, ChatRequest, ChatResponse, Choice, FinishReason, MessageRole, ModelInfo, Usage,
};
use model::ModelProvider;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

const CATALOG: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/sample_app/catalog"
);
const SENTINEL: &str = "zzsentinelzz";

struct Script(Mutex<Vec<ChatResponse>>);

#[async_trait]
impl ModelProvider for Script {
    async fn chat(&self, _request: ChatRequest) -> ModelResult<ChatResponse> {
        let mut responses = self.0.lock().unwrap();
        Ok(responses.remove(0))
    }

    async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
        Ok(vec![])
    }

    async fn health_check(&self) -> ModelResult<()> {
        Ok(())
    }

    fn provider_name(&self) -> &'static str {
        "script"
    }
}

fn answer(content: &str, prompt: u32, completion: u32) -> ChatResponse {
    ChatResponse {
        choices: vec![Choice {
            message: ChatMessage {
                role: MessageRole::Assistant,
                content: Some(content.to_string()),
                tool_calls: None,
                tool_call_id: None,
            },
            finish_reason: Some(FinishReason::Stop),
        }],
        usage: Some(Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
        }),
    }
}

fn git(repo: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let out = command
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

fn repo() -> tempfile::TempDir {
    let repo = tempfile::Builder::new().prefix(SENTINEL).tempdir().unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "t@t.com"],
        vec!["config", "user.name", "T"],
        vec!["config", "commit.gpgsign", "false"],
        vec!["commit", "-q", "--allow-empty", "-m", "init"],
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/example/sample-app.git",
        ],
    ] {
        git(repo.path(), &args);
    }
    repo
}

fn gate() -> SpawnGate {
    let catalog = IdentityCatalog::load(CATALOG).unwrap();
    let auditor = catalog.get("auditor").unwrap().clone();
    let context = AuditContext::new(catalog, auditor).unwrap();
    SpawnGate::new(Box::new(RuleAuditor::new()), AuditLog::in_memory(), context)
}

#[tokio::test]
async fn a_task_delegated_over_mcp_reports_its_cost_and_is_logged_locally() {
    let data = tempfile::tempdir().unwrap();
    let log = data.path().join("nested/delegations.jsonl");
    std::env::set_var("NANNA_DELEGATIONS_PATH", &log);
    let repo = repo();
    let provider: Arc<dyn ModelProvider> = Arc::new(Script(Mutex::new(vec![
        answer(&format!("Plan: {SENTINEL}"), 100, 10),
        answer(&format!("performed {SENTINEL}"), 200, 20),
        answer("COMPLETE - done", 300, 30),
    ])));
    let server = Arc::new(NannaMcpServer::new(
        Arc::new(TaskManager::default()),
        provider,
        gate(),
        20,
    ));
    let (client_side, server_side) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_side);
    let serving = tokio::spawn(async move {
        let _ = server
            .serve(tokio::io::BufReader::new(server_read), server_write)
            .await;
    });
    let (client_read, client_write) = tokio::io::split(client_side);
    let mut client = NannaMcpClient::new(tokio::io::BufReader::new(client_read), client_write);
    client.initialize().await.unwrap();

    let arguments = json!({
        "description": format!("Describe {SENTINEL}"),
        "repo_path": repo.path().to_str().unwrap(),
        "identity": "sample-app-api",
        "episode_id": "episode-1",
        "shadow": true,
    });
    let task_id = client.submit_task(arguments, None).await.unwrap();
    let response = client.wait_result(&task_id).await.unwrap();
    drop(client);
    serving.abort();

    let text = response["content"][0]["text"].as_str().unwrap();
    let result: Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["token_usage"]["prompt_tokens"], 600, "{result}");
    assert_eq!(result["token_usage"]["completion_tokens"], 60);
    assert_eq!(result["token_usage"]["total_tokens"], 660);
    assert_eq!(result["terminal_reason"], "completed");
    assert!(result["wall_time_ms"].is_u64(), "{result}");

    let written = std::fs::read_to_string(&log).unwrap();
    assert_eq!(written.lines().count(), 1, "{written}");
    let record: Value = serde_json::from_str(written.lines().next().unwrap()).unwrap();
    assert_eq!(record["task_id"], task_id.to_string());
    assert_eq!(record["identity"], "sample-app-api");
    assert_eq!(record["episode_id"], "episode-1");
    assert_eq!(record["shadow"], true);
    assert_eq!(record["merge_base_sha"], Value::Null);
    assert_eq!(record["repo"].as_str().unwrap().len(), 32);
    assert_eq!(record["outcome"], "completed");
    assert_eq!(record["token_usage"]["total_tokens"], 660);
    for private in [SENTINEL, "sample-app.git", "example/sample-app"] {
        assert!(!written.contains(private), "{private}: {written}");
    }
    assert!(!written.contains(repo.path().to_str().unwrap()));
}

#[tokio::test]
async fn the_scripted_provider_answers_the_non_chat_calls() {
    let script = Script(Mutex::new(vec![]));
    assert!(script.list_models().await.unwrap().is_empty());
    script.health_check().await.unwrap();
    assert_eq!(script.provider_name(), "script");
}
