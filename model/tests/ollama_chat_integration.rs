use model::{
    ChatMessage, ChatRequest, ChatResponse, FinishReason, FunctionDefinition, JsonSchema,
    ModelProvider, OllamaConfig, OllamaProvider, PropertySchema, SchemaType, ToolDefinition,
};
use std::collections::HashMap;
use std::time::Duration;

const MODEL: &str = "qwen3:0.6b";
const TIMEOUT: Duration = Duration::from_secs(120);

fn make_provider() -> OllamaProvider {
    OllamaProvider::new(
        OllamaConfig::default()
            .with_base_url(configured_base_url())
            .with_timeout(TIMEOUT),
    )
    .expect("provider creation")
}

const REQUIRE_ENV: &str = "NANNA_REQUIRE_OLLAMA";

const URL_ENV: &str = "NANNA_OLLAMA_URL";

fn configured_base_url() -> String {
    std::env::var(URL_ENV)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OllamaConfig::default().base_url)
}

fn tags_url_for(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    format!("{base}/api/tags")
}

fn tags_url() -> String {
    tags_url_for(&configured_base_url())
}

fn strict_from(value: Option<&str>) -> bool {
    matches!(value, Some(v) if !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

fn skip_or_fail(strict: bool, reason: &str) -> Option<OllamaProvider> {
    if strict {
        panic!("{REQUIRE_ENV} is set but Ollama is not usable: {reason}");
    }
    eprintln!("SKIPPED (not run, not passed): {reason}");
    None
}
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
enum ProbeOutcome {
    Ready,
    ModelMissing,
    Unreadable,
}

fn classify_tags(body: &str, model: &str) -> ProbeOutcome {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return ProbeOutcome::Unreadable;
    };
    let Some(models) = value.get("models").and_then(|m| m.as_array()) else {
        return ProbeOutcome::Unreadable;
    };
    let present = models.iter().any(|m| {
        ["name", "model"]
            .iter()
            .filter_map(|k| m.get(*k).and_then(|v| v.as_str()))
            .any(|n| n == model)
    });
    if present {
        ProbeOutcome::Ready
    } else {
        ProbeOutcome::ModelMissing
    }
}

async fn probe(url: &str, model: &str) -> Result<ProbeOutcome, String> {
    let client = reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let response = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let body = response.text().await.map_err(|e| e.to_string())?;
    Ok(classify_tags(&body, model))
}

async fn ready_provider() -> Option<OllamaProvider> {
    let strict = strict_from(std::env::var(REQUIRE_ENV).ok().as_deref());
    ready_provider_at(&tags_url(), strict).await
}

async fn ready_provider_at(url: &str, strict: bool) -> Option<OllamaProvider> {
    match probe(url, MODEL).await {
        Ok(ProbeOutcome::Ready) => Some(make_provider()),
        Ok(ProbeOutcome::ModelMissing) => skip_or_fail(
            strict,
            &format!("Ollama at {url} does not have model {MODEL}; run `ollama pull {MODEL}`"),
        ),
        Ok(ProbeOutcome::Unreadable) => {
            skip_or_fail(strict, &format!("{url} did not return an Ollama tag list"))
        }
        Err(e) => skip_or_fail(strict, &format!("no Ollama reachable at {url}: {e}")),
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn tags_url_derives_from_default_config_base() {
        assert_eq!(
            tags_url_for(&OllamaConfig::default().base_url),
            "http://localhost:11434/api/tags"
        );
    }

    #[test]
    fn tags_url_for_normalises_base() {
        assert_eq!(tags_url_for("http://h:1/"), "http://h:1/api/tags");
        assert_eq!(tags_url_for("http://h:1/v1"), "http://h:1/api/tags");
    }

    #[test]
    fn strict_mode_parsing() {
        assert!(!strict_from(None));
        assert!(!strict_from(Some("")));
        assert!(!strict_from(Some("0")));
        assert!(!strict_from(Some("false")));
        assert!(strict_from(Some("1")));
        assert!(strict_from(Some("true")));
    }

    #[test]
    fn non_strict_skip_returns_none() {
        assert!(skip_or_fail(false, "why").is_none());
    }

    #[test]
    #[should_panic(expected = "NANNA_REQUIRE_OLLAMA is set but Ollama is not usable: why")]
    fn strict_skip_panics() {
        let _ = skip_or_fail(true, "why");
    }

    #[test]
    fn classify_ready_when_model_listed() {
        let body = r#"{"models":[{"name":"qwen3:0.6b","model":"qwen3:0.6b"}]}"#;
        assert_eq!(classify_tags(body, "qwen3:0.6b"), ProbeOutcome::Ready);
    }

    #[test]
    fn classify_model_missing_on_empty_or_other_models() {
        assert_eq!(
            classify_tags(r#"{"models":[]}"#, "qwen3:0.6b"),
            ProbeOutcome::ModelMissing
        );
        assert_eq!(
            classify_tags(r#"{"models":[{"name":"gemma4:e4b"}]}"#, "qwen3:0.6b"),
            ProbeOutcome::ModelMissing
        );
    }

    #[test]
    fn classify_does_not_prefix_match() {
        assert_eq!(
            classify_tags(r#"{"models":[{"name":"qwen3:0.6b-q8"}]}"#, "qwen3:0.6b"),
            ProbeOutcome::ModelMissing
        );
    }

    #[test]
    fn classify_unreadable_on_garbage() {
        assert_eq!(classify_tags("not json", "m"), ProbeOutcome::Unreadable);
        assert_eq!(classify_tags(r#"{"x":1}"#, "m"), ProbeOutcome::Unreadable);
    }

    #[tokio::test]
    async fn probe_errors_when_nothing_listens() {
        assert!(probe("http://127.0.0.1:1/api/tags", "m").await.is_err());
    }

    #[tokio::test]
    async fn probe_errors_on_non_success_status() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        });
        let r = probe(&format!("http://{addr}/api/tags"), "m").await;
        assert!(r.unwrap_err().contains("500"));
    }

    #[tokio::test]
    async fn probe_classifies_served_tag_list() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let body = r#"{"models":[{"name":"m:1"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });
        let r = probe(&format!("http://{addr}/api/tags"), "m:1").await;
        assert_eq!(r.unwrap(), ProbeOutcome::Ready);
    }

    async fn serve_once(body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });
        format!("http://{addr}/api/tags")
    }

    #[tokio::test]
    async fn wrong_service_probe_is_unreadable() {
        let url = serve_once(r#"{"ok":true}"#).await;
        assert_eq!(probe(&url, MODEL).await.unwrap(), ProbeOutcome::Unreadable);
    }

    #[tokio::test]
    async fn wrong_service_skips_when_not_strict() {
        let url = serve_once(r#"{"ok":true}"#).await;
        assert!(ready_provider_at(&url, false).await.is_none());
    }

    #[tokio::test]
    #[should_panic(expected = "did not return an Ollama tag list")]
    async fn wrong_service_panics_when_strict() {
        let url = serve_once(r#"{"ok":true}"#).await;
        let _ = ready_provider_at(&url, true).await;
    }

    #[tokio::test]
    #[should_panic(expected = "does not have model")]
    async fn missing_model_panics_when_strict() {
        let url = serve_once(r#"{"models":[{"name":"other:1"}]}"#).await;
        let _ = ready_provider_at(&url, true).await;
    }

    #[tokio::test]
    #[should_panic(expected = "no Ollama reachable")]
    async fn dead_port_panics_when_strict() {
        let _ = ready_provider_at("http://127.0.0.1:1/api/tags", true).await;
    }

    #[tokio::test]
    async fn model_key_only_entry_is_ready() {
        let url = serve_once(r#"{"models":[{"model":"qwen3:0.6b"}]}"#).await;
        assert!(ready_provider_at(&url, true).await.is_some());
    }
}

fn assert_valid_response(response: &ChatResponse) {
    assert!(!response.choices.is_empty(), "choices must not be empty");
    let choice = &response.choices[0];
    assert!(
        choice.finish_reason.is_some(),
        "finish_reason must be present"
    );
}

#[tokio::test]
#[ignore]
async fn test_health_check() {
    let Some(provider) = ready_provider().await else {
        return;
    };

    let result = tokio::time::timeout(TIMEOUT, provider.health_check()).await;
    let health = result.expect("health_check timed out");
    health.expect("health_check failed");

    let models = tokio::time::timeout(TIMEOUT, provider.list_models())
        .await
        .expect("list_models timed out")
        .expect("list_models failed");

    assert!(!models.is_empty(), "model list must not be empty");
    assert!(
        models.iter().any(|m| m.name.starts_with("qwen3")),
        "qwen3 model must be present, found: {:?}",
        models.iter().map(|m| &m.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
#[ignore]
async fn test_basic_chat() {
    let Some(provider) = ready_provider().await else {
        return;
    };
    let request = ChatRequest::new(MODEL, vec![ChatMessage::user("What is 2+2?")]);

    let response = tokio::time::timeout(TIMEOUT, provider.chat(request))
        .await
        .expect("chat timed out")
        .expect("chat failed");

    assert_eq!(response.choices.len(), 1);

    let choice = &response.choices[0];
    assert!(
        matches!(choice.finish_reason, Some(FinishReason::Stop)),
        "expected Stop, got {:?}",
        choice.finish_reason
    );

    let content = choice.message.content.as_ref().expect("content must exist");
    assert!(!content.is_empty(), "content must not be empty");

    let usage = response.usage.as_ref().expect("usage must exist");
    assert!(usage.prompt_tokens > 0, "prompt_tokens must be > 0");
    assert!(usage.completion_tokens > 0, "completion_tokens must be > 0");
}

#[tokio::test]
#[ignore]
async fn test_chat_with_system_message() {
    let Some(provider) = ready_provider().await else {
        return;
    };
    let request = ChatRequest::new(
        MODEL,
        vec![
            ChatMessage::system(
                "You are a helpful assistant. Always respond in exactly one sentence.",
            ),
            ChatMessage::user("What is the capital of France?"),
        ],
    );

    let response = tokio::time::timeout(TIMEOUT, provider.chat(request))
        .await
        .expect("chat timed out")
        .expect("chat failed");

    assert_valid_response(&response);

    let content = response.choices[0]
        .message
        .content
        .as_ref()
        .expect("content must exist");
    assert!(!content.is_empty(), "content must not be empty");
}

#[tokio::test]
#[ignore]
async fn test_chat_with_tool_definitions() {
    let Some(provider) = ready_provider().await else {
        return;
    };

    let mut properties = HashMap::new();
    properties.insert(
        "location".to_string(),
        PropertySchema {
            schema_type: SchemaType::String,
            description: Some("The city and state, e.g. San Francisco, CA".to_string()),
            items: None,
        },
    );

    let tool = ToolDefinition {
        function: FunctionDefinition {
            name: "get_weather".to_string(),
            description: "Get the current weather in a given location".to_string(),
            parameters: JsonSchema {
                schema_type: SchemaType::Object,
                properties: Some(properties),
                required: Some(vec!["location".to_string()]),
            },
        },
    };

    let request = ChatRequest::new(
        MODEL,
        vec![ChatMessage::user(
            "What is the current weather in San Francisco?",
        )],
    )
    .with_tools(vec![tool]);

    let response = tokio::time::timeout(TIMEOUT, provider.chat(request))
        .await
        .expect("chat timed out")
        .expect("chat failed");

    assert_valid_response(&response);
    let choice = &response.choices[0];

    match &choice.finish_reason {
        Some(FinishReason::ToolCalls) => {
            let tool_calls = choice
                .message
                .tool_calls
                .as_ref()
                .expect("tool_calls must exist when finish_reason is ToolCalls");
            assert!(!tool_calls.is_empty(), "tool_calls must not be empty");
            for tc in tool_calls {
                assert!(
                    !tc.function.name.is_empty(),
                    "tool call function name must not be empty"
                );
            }
        }
        Some(FinishReason::Stop) => {
            let content = choice
                .message
                .content
                .as_ref()
                .expect("content must exist when model answers directly");
            assert!(!content.is_empty(), "content must not be empty");
        }
        other => panic!("unexpected finish_reason: {:?}", other),
    }
}

#[tokio::test]
#[ignore]
async fn test_chat_response_structure() {
    let Some(provider) = ready_provider().await else {
        return;
    };
    let request = ChatRequest::new(MODEL, vec![ChatMessage::user("Say hello.")]);

    let response = tokio::time::timeout(TIMEOUT, provider.chat(request))
        .await
        .expect("chat timed out")
        .expect("chat failed");

    assert!(!response.choices.is_empty(), "choices must not be empty");

    let usage = response.usage.as_ref().expect("usage must be present");
    assert_eq!(
        usage.total_tokens,
        usage.prompt_tokens + usage.completion_tokens,
        "total_tokens must equal prompt_tokens + completion_tokens"
    );
}

#[tokio::test]
#[ignore]
async fn test_invalid_model_returns_error() {
    let Some(provider) = ready_provider().await else {
        return;
    };
    let request = ChatRequest::new("nonexistent-model-xyz", vec![ChatMessage::user("Hello")]);

    let result = tokio::time::timeout(TIMEOUT, provider.chat(request))
        .await
        .expect("chat timed out");

    assert!(result.is_err(), "expected error for nonexistent model");
}

#[tokio::test]
#[ignore]
async fn test_ollama_chat_preserves_roles() {
    let Some(provider) = ready_provider().await else {
        return;
    };

    let messages = vec![
        ChatMessage::system("You are a helpful assistant. Be concise."),
        ChatMessage::user("My name is Alice."),
        ChatMessage::assistant("Hello Alice, nice to meet you!"),
        ChatMessage::user("What is my name?"),
    ];
    let request = ChatRequest::new(MODEL, messages);

    let response = tokio::time::timeout(TIMEOUT, provider.chat(request))
        .await
        .expect("chat timed out")
        .expect("chat failed");

    assert_valid_response(&response);

    let content = response.choices[0]
        .message
        .content
        .as_ref()
        .expect("content must exist");

    assert!(
        content.to_lowercase().contains("alice"),
        "model should recall the name Alice from conversation history, got: {}",
        content
    );
}

#[tokio::test]
#[ignore]
async fn test_ollama_tool_calling_roundtrip() {
    let Some(provider) = ready_provider().await else {
        return;
    };

    let mut properties = HashMap::new();
    properties.insert(
        "city".to_string(),
        PropertySchema {
            schema_type: SchemaType::String,
            description: Some("The city to get weather for".to_string()),
            items: None,
        },
    );

    let tool = ToolDefinition {
        function: FunctionDefinition {
            name: "get_weather".to_string(),
            description: "Get current weather for a city".to_string(),
            parameters: JsonSchema {
                schema_type: SchemaType::Object,
                properties: Some(properties),
                required: Some(vec!["city".to_string()]),
            },
        },
    };

    let request = ChatRequest::new(
        MODEL,
        vec![ChatMessage::user("What is the weather in London?")],
    )
    .with_tools(vec![tool.clone()]);

    let first_response = tokio::time::timeout(TIMEOUT, provider.chat(request))
        .await
        .expect("first chat timed out")
        .expect("first chat failed");

    assert_valid_response(&first_response);
    let first_choice = &first_response.choices[0];

    let tool_calls = match &first_choice.finish_reason {
        Some(FinishReason::ToolCalls) => first_choice
            .message
            .tool_calls
            .as_ref()
            .expect("tool_calls must be present"),
        Some(FinishReason::Stop) => {
            eprintln!("Model answered directly without tool call — skipping roundtrip assertion");
            return;
        }
        other => panic!("unexpected finish_reason: {:?}", other),
    };

    assert!(!tool_calls.is_empty(), "must have at least one tool call");
    assert_eq!(tool_calls[0].function.name, "get_weather");

    let mut messages = vec![ChatMessage::user("What is the weather in London?")];
    messages.push(first_choice.message.clone());
    messages.push(ChatMessage::tool_response(
        tool_calls[0].id.clone(),
        r#"{"temperature": "15°C", "condition": "Cloudy"}"#,
    ));

    let second_request = ChatRequest::new(MODEL, messages).with_tools(vec![tool]);

    let second_response = tokio::time::timeout(TIMEOUT, provider.chat(second_request))
        .await
        .expect("second chat timed out")
        .expect("second chat failed");

    assert_valid_response(&second_response);
    assert_eq!(
        second_response.choices[0].finish_reason,
        Some(FinishReason::Stop),
        "final response should be Stop after tool result"
    );

    let final_content = second_response.choices[0]
        .message
        .content
        .as_ref()
        .expect("final content must exist");
    assert!(
        !final_content.is_empty(),
        "final response must contain content"
    );
}
